// Observation only. The recorder has its own filter, lifetime and frame clock.
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#include <errno.h>
#include <mach/mach_time.h>
#include <stdatomic.h>
#include <string.h>

// Same layout as FilterCacheState. A resident filter needs an exact match,
// including ordered-out windows, before it can serve another read.
typedef struct {
    uint64_t generation;
    uint32_t display, ids[3];
} DDObservationKey;
extern bool dd_observation_current(DDObservationKey key);
extern bool dd_observation_fits(uint32_t width, uint32_t height, size_t stride);

#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunguarded-availability-new"

// SCStream.h specifies mach absolute time for SCStreamFrameInfoDisplayTime.
// Both bounds are raw host ticks, including on machines with a non-1:1
// mach_timebase_info. Do not compare against CMSampleBuffer PTS or nanoseconds.
static bool fresh_frame(NSDictionary *info, uint64_t barrier, uint64_t now) {
    NSNumber *status = info[SCStreamFrameInfoStatus];
    NSNumber *time = info[SCStreamFrameInfoDisplayTime];
    if (![status isKindOfClass:NSNumber.class] || status.integerValue != SCFrameStatusComplete ||
        ![time isKindOfClass:NSNumber.class]) return false;
    uint64_t displayed = time.unsignedLongLongValue;
    return barrier && displayed >= barrier && displayed <= now;
}

// Never retain a sample or IOSurface. Write directly into the one Rust-owned
// destination while the callback borrows the read-only pixel buffer.
static int copy_frame(CVPixelBufferRef buffer, uint32_t width, uint32_t height, uint8_t *rgba) {
    if (!buffer || CVPixelBufferGetPixelFormatType(buffer) != kCVPixelFormatType_32BGRA ||
        CVPixelBufferGetWidth(buffer) != width || CVPixelBufferGetHeight(buffer) != height)
        return EINVAL;
    size_t stride = CVPixelBufferGetBytesPerRow(buffer);
    if (!dd_observation_fits(width, height, stride)) return EOVERFLOW;
    if (CVPixelBufferLockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess)
        return EIO;
    const uint8_t *base = CVPixelBufferGetBaseAddress(buffer);
    if (base) {
        for (size_t y = 0; y < height; ++y) {
            const uint8_t *src = base + y * stride;
            for (size_t x = 0; x < width; ++x, src += 4, rgba += 4) {
                rgba[0] = src[2];
                rgba[1] = src[1];
                rgba[2] = src[0];
                rgba[3] = src[3];
            }
        }
    }
    CVReturn unlocked = CVPixelBufferUnlockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly);
    return base && unlocked == kCVReturnSuccess ? 0 : EIO;
}

typedef enum { DDOff, DDStarting, DDRunning, DDStopping } DDPhase;

// One owner per MacDesktop, including its clones. Only the serial sample
// queue touches the stream or the borrowed destination. The group holds a
// lifetime ticket from content lookup through stop and the final queue fence.
@interface DDObservation : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    dispatch_queue_t queue;
    dispatch_group_t callbacks;
    _Atomic(bool) userStopped;
    _Atomic(uint64_t) revision;
    DDPhase phase;
    DDObservationKey key;
    uint32_t width, height;
    uint64_t barrier;
    uint8_t *destination;
    dispatch_semaphore_t done;
    int64_t status;
@private
    SCStream *_stream;
    dispatch_source_t _timer;
    BOOL _retiring, _earlyFrame;
}
- (void)start;
- (void)retire:(int64_t)reason;
- (void)cancelTimer;
- (void)expireAfter:(uint64_t)seconds;
@end

@implementation DDObservation
- (instancetype)init {
    if ((self = [super init])) {
        queue = dispatch_queue_create("deskdive.observation", DISPATCH_QUEUE_SERIAL);
        callbacks = dispatch_group_create();
        atomic_init(&userStopped, false);
        atomic_init(&revision, 0);
    }
    return self;
}

- (void)observeError:(NSError *)error {
    if (error.code == SCStreamErrorUserStopped && [error.domain isEqualToString:SCStreamErrorDomain])
        atomic_store(&userStopped, true);
}

- (void)finishRead:(int64_t)result {
    if (!destination) return;
    destination = NULL;
    status = result;
    dispatch_semaphore_signal(done);
}

- (void)cancelTimer {
    if (_timer) dispatch_source_cancel(_timer);
    _timer = nil;
}

- (void)expireAfter:(uint64_t)seconds {
    _timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, queue);
    int64_t delay = MIN(seconds, INT64_MAX / NSEC_PER_SEC) * NSEC_PER_SEC;
    dispatch_source_set_timer(_timer, dispatch_time(DISPATCH_TIME_NOW, delay), DISPATCH_TIME_FOREVER, 0);
    __weak DDObservation *owner = self;
    dispatch_source_set_event_handler(_timer, ^{ [owner retire:ECANCELED]; });
    dispatch_resume(_timer);
}

- (void)detach {
    [self cancelTimer];
    phase = DDStopping;
    [_stream removeStreamOutput:self type:SCStreamOutputTypeScreen error:NULL];
    _stream = nil;
    // A sample may already be enqueued when removal completes.
    dispatch_group_async(callbacks, queue, ^{
        self->phase = DDOff;
        self->_retiring = NO;
        dispatch_group_leave(self->callbacks);
    });
}

- (void)retire:(int64_t)reason {
    [self cancelTimer];
    [self finishRead:reason];
    if (phase == DDOff || phase == DDStopping) return;
    _retiring = YES;
    // Never issue stop before the outstanding start completion.
    if (phase == DDStarting) return;
    phase = DDStopping;
    dispatch_group_enter(callbacks);
    [_stream stopCaptureWithCompletionHandler:^(NSError *error) {
        [self observeError:error];
        dispatch_group_async(self->callbacks, self->queue, ^{ [self detach]; });
        dispatch_group_leave(self->callbacks);
    }];
}

- (void)startWithContent:(SCShareableContent *)content error:(NSError *)error {
    if (_retiring || atomic_load(&userStopped) || error || !content || !dd_observation_current(key)) {
        [self finishRead:error.code ?: ECANCELED];
        [self detach];
        return;
    }
    SCDisplay *display = nil;
    for (SCDisplay *candidate in content.displays) {
        if (candidate.displayID == key.display) { display = candidate; break; }
    }
    NSMutableArray<SCWindow *> *excluded = [NSMutableArray array];
    for (size_t i = 0; i < 3; ++i) {
        if (!key.ids[i]) continue;
        SCWindow *match = nil;
        for (SCWindow *window in content.windows) {
            if (window.windowID == key.ids[i]) { match = window; break; }
        }
        if (!match) {
            [self finishRead:ENOENT];
            [self detach];
            return;
        }
        [excluded addObject:match];
    }
    SCContentFilter *filter = display ?
        [[SCContentFilter alloc] initWithDisplay:display excludingWindows:excluded] : nil;
    SCStreamConfiguration *config = [SCStreamConfiguration new];
    config.width = width;
    config.height = height;
    config.pixelFormat = kCVPixelFormatType_32BGRA;
    config.showsCursor = NO;
    config.queueDepth = 3;
    _stream = filter ? [[SCStream alloc] initWithFilter:filter configuration:config delegate:self] : nil;
    NSError *outputError = nil;
    if (![_stream addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:queue
                            error:&outputError]) {
        [self observeError:outputError];
        [self finishRead:outputError.code ?: EIO];
        [self detach];
        return;
    }
    dispatch_group_enter(callbacks);
    [_stream startCaptureWithCompletionHandler:^(NSError *startError) {
        [self observeError:startError];
        dispatch_group_async(self->callbacks, self->queue, ^{
            if (startError) {
                [self finishRead:startError.code ?: EIO];
                [self detach];
                return;
            }
            self->phase = DDRunning;
            if (self->_retiring) [self retire:ECANCELED];
            else if (self->_earlyFrame) [self finishRead:0];
        });
        dispatch_group_leave(self->callbacks);
    }];
}

- (void)start {
    dispatch_group_enter(callbacks); // lifetime ticket, released by the detach fence
    _earlyFrame = NO;
    phase = DDStarting;
    dispatch_group_enter(callbacks);
    [SCShareableContent getShareableContentExcludingDesktopWindows:NO onScreenWindowsOnly:NO
        completionHandler:^(SCShareableContent *content, NSError *error) {
            [self observeError:error];
            dispatch_group_async(self->callbacks, self->queue, ^{
                [self startWithContent:content error:error];
            });
            dispatch_group_leave(self->callbacks);
        }];
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    dispatch_group_enter(callbacks);
    [self observeError:error];
    dispatch_group_async(callbacks, queue, ^{
        if (stream == self->_stream) {
            [self finishRead:error.code ?: EIO];
            if (self->phase == DDRunning) [self detach];
            else if (self->phase == DDStarting) self->_retiring = YES;
        }
    });
    dispatch_group_leave(callbacks);
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample
        ofType:(SCStreamOutputType)type {
    if (!destination || (phase != DDRunning && phase != DDStarting) || stream != _stream ||
        type != SCStreamOutputTypeScreen || !CMSampleBufferIsValid(sample)) return;
    @autoreleasepool {
        NSArray *items = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
        if (!fresh_frame(items.firstObject, barrier, mach_absolute_time())) return;
        if (atomic_load(&userStopped) || !dd_observation_current(key)) {
            [self retire:ECANCELED];
            return;
        }
        int result = copy_frame(CMSampleBufferGetImageBuffer(sample), width, height, destination);
        // On a static screen the only complete frame can precede the start
        // acknowledgement. Keep it in the existing destination until then.
        if (!result && phase == DDStarting) _earlyFrame = YES;
        else [self finishRead:result];
    }
}
@end

void *dd_observation_create(void) {
    if (@available(macOS 12.3, *)) return (__bridge_retained void *)[DDObservation new];
    return NULL;
}

void dd_observation_retire(void *handle) {
    DDObservation *owner = (__bridge DDObservation *)handle;
    atomic_fetch_add(&owner->revision, 1);
    dispatch_group_async(owner->callbacks, owner->queue, ^{ [owner retire:ECANCELED]; });
}

void dd_observation_release(void *handle) {
    dd_observation_retire(handle);
    DDObservation *owner = (__bridge_transfer DDObservation *)handle;
    (void)owner;
}

bool dd_observation_idle(void *handle) {
    DDObservation *owner = (__bridge DDObservation *)handle;
    return dispatch_group_wait(owner->callbacks, DISPATCH_TIME_NOW) == 0;
}

// A NULL destination requests clearance for a non-resident capture. It never
// starts a producer. No retired generation can race a replacement or Part A.
int64_t dd_observation_read(void *handle, DDObservationKey requested, uint32_t w, uint32_t h,
                            uint64_t idleSecs, uint8_t *rgba) {
    @autoreleasepool {
        DDObservation *owner = (__bridge DDObservation *)handle;
        uint64_t revision = atomic_load(&owner->revision);
        if (atomic_load(&owner->userStopped)) return INT64_MIN;
        dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC);
        __block BOOL reuse;
        dispatch_sync(owner->queue, ^{
            reuse = rgba && owner->phase == DDRunning && owner->width == w && owner->height == h &&
                memcmp(&owner->key, &requested, sizeof(requested)) == 0;
            if (reuse) [owner cancelTimer];
            else [owner retire:ECANCELED];
        });
        if (!reuse && dispatch_group_wait(owner->callbacks, deadline)) return ETIMEDOUT;
        if (atomic_load(&owner->userStopped)) return INT64_MIN;
        if (revision != atomic_load(&owner->revision)) return ECANCELED;
        if (!rgba) return 0;
        if (!idleSecs || !dd_observation_fits(w, h, (size_t)w * 4)) return EINVAL;

        dispatch_semaphore_t ready = dispatch_semaphore_create(0);
        dispatch_sync(owner->queue, ^{
            if (atomic_load(&owner->userStopped) || revision != atomic_load(&owner->revision) ||
                !dd_observation_current(requested) ||
                (owner->phase != DDOff && owner->phase != DDRunning)) {
                owner->status = ECANCELED;
                dispatch_semaphore_signal(ready);
                return;
            }
            owner->key = requested;
            owner->width = w;
            owner->height = h;
            owner->done = ready;
            owner->destination = rgba;
            owner->barrier = mach_absolute_time();
            if (owner->phase == DDOff) [owner start];
        });
        long timedOut = dispatch_semaphore_wait(ready, deadline);
        __block int64_t result;
        // This fence revokes the caller's memory even after a late completion.
        dispatch_sync(owner->queue, ^{
            if (timedOut) [owner retire:ETIMEDOUT];
            result = timedOut ? ETIMEDOUT : owner->status;
            owner->done = nil;
            if (result || owner->phase != DDRunning) {
                [owner retire:ECANCELED];
                if (!result) result = ECANCELED;
            } else {
                [owner expireAfter:idleSecs];
            }
        });
        if (atomic_load(&owner->userStopped)) return INT64_MIN;
        return revision == atomic_load(&owner->revision) ? result : ECANCELED;
    }
}
#pragma clang diagnostic pop
