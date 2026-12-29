#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#include <errno.h>

typedef void (^CaptureCompletion)(CGImageRef, NSError *);

enum {
    CaptureSuccess,
    CaptureLateImage,
    CaptureLateSignal,
    CaptureDisplayError,
    CaptureHidePanel,
    CaptureMissingPanel,
    CaptureLateContent,
    CaptureConcurrent,
    CaptureHidePanelDuringLookup,
    CaptureRetiredPanel,
    CaptureUnrequestedDisplay,
    CaptureStaleCacheLookup,
    CapturePartialLookupTimeout,
    CaptureWarmTimeout,
    CaptureWarmReverseTimeout,
    CaptureWarmDisplayTimeout,
    CaptureOlderTimeoutAfterReuse,
    CaptureOlderTimeoutAfterPartialReuse,
    CaptureRestoreAfterEviction,
    CaptureRestorePartialAfterEviction,
    CaptureSkipRestoreAfterHudChange,
    CaptureSkipRestoreAfterReplacement,
    CaptureSkipStalePublication,
    CaptureMissingDisplay,
    CaptureSkipRestoreAfterNewerFailure,
    CaptureAtDeadline,
    CaptureSingleDisplay,
    CapturePartialSubmissionTimeout,
    CaptureLookupError,
    CaptureMissingContent,
    CaptureImageWithError,
    CaptureScaledDisplay,
};

// Keep in sync with CaptureStats in screen.rs.
typedef struct {
    uint32_t lookups, starts, excluded[2], completed, late, failure, waitTimedOut, cachedDisplays;
    uint32_t idleBeforeLate, idleAfterLate;
    int64_t newerStatus, newestStatus;
} CaptureStats;

typedef struct {
    CaptureStats *stats;
    const CGImageRef *images;
    CaptureCompletion callbacks[2];
    dispatch_block_t afterWait;
    dispatch_block_t pauseBeforeDelivery;
    const uint64_t *hudGeneration;
    dispatch_time_t now;
    uint32_t scenario;
    uint32_t delivered;
} Fixture;

static _Thread_local Fixture *fixture;
static const dispatch_time_t start = NSEC_PER_SEC;
static const dispatch_time_t onTime = 2500 * NSEC_PER_MSEC;
static const dispatch_time_t late = 3500 * NSEC_PER_MSEC;

@interface FixtureDisplay : NSObject
@property uint32_t displayID;
@end
@implementation FixtureDisplay
@end

@interface FixtureWindow : NSObject
@property uint32_t windowID;
@end
@implementation FixtureWindow
@end

@interface FixtureContent : NSObject
@property NSArray<FixtureDisplay *> *displays;
@property NSArray<FixtureWindow *> *windows;
@end
@implementation FixtureContent
+ (void)getShareableContentExcludingDesktopWindows:(BOOL)exclude onScreenWindowsOnly:(BOOL)onScreen
    completionHandler:(void (^)(FixtureContent *, NSError *))handler {
    ++fixture->stats->lookups;
    fixture->now += 2 * NSEC_PER_SEC;
    FixtureContent *content = [FixtureContent new];
    FixtureDisplay *left = [FixtureDisplay new], *right = [FixtureDisplay new];
    left.displayID = 1;
    right.displayID = 2;
    content.displays = @[right, left];
    if (fixture->scenario == CaptureMissingDisplay && fixture->delivered) {
        content.displays = @[left];
    } else if (fixture->scenario == CaptureUnrequestedDisplay) {
        FixtureDisplay *unrequested = [FixtureDisplay new];
        unrequested.displayID = 3;
        content.displays = @[unrequested, right, left];
    }
    FixtureWindow *canvas = [FixtureWindow new], *pill = [FixtureWindow new];
    FixtureWindow *other = [FixtureWindow new];
    canvas.windowID = 1;
    pill.windowID = 2;
    other.windowID = 3;
    content.windows = fixture->scenario == CaptureMissingPanel || fixture->delivered ||
        (fixture->scenario == CaptureHidePanelDuringLookup && onScreen)
        ? @[pill, canvas] : @[pill, other, canvas];
    if (fixture->scenario == CaptureLateContent ||
        (fixture->scenario == CapturePartialLookupTimeout && fixture->delivered)) {
        fixture->afterWait = ^{ handler(content, nil); };
    } else if (fixture->delivered && fixture->scenario == CaptureLookupError) {
        handler(content, [NSError errorWithDomain:@"fixture" code:43 userInfo:nil]);
    } else if (fixture->delivered && fixture->scenario == CaptureMissingContent) {
        handler(nil, nil);
    } else {
        handler(content, nil);
    }
}
@end

@interface FixtureFilter : NSObject
@property uint32_t display;
@end
@implementation FixtureFilter
- (instancetype)initWithDisplay:(FixtureDisplay *)display excludingWindows:(NSArray<FixtureWindow *> *)windows {
    if (display.displayID == 3) return nil;
    if ((self = [super init])) {
        _display = display.displayID;
        uint32_t mask = 0;
        for (FixtureWindow *window in windows) mask |= 1U << (window.windowID - 1);
        fixture->stats->excluded[_display - 1] = mask;
    }
    return self;
}
@end

@interface FixtureConfiguration : NSObject
@property size_t width, height;
@property uint32_t pixelFormat;
@property NSInteger queueDepth;
@property BOOL showsCursor;
@end
@implementation FixtureConfiguration
@end

@interface FixtureManager : NSObject
@end
@implementation FixtureManager
+ (void)captureImageWithFilter:(FixtureFilter *)filter configuration:(FixtureConfiguration *)config
    completionHandler:(CaptureCompletion)handler {
    ++fixture->stats->starts;
    size_t index = filter.display - 1;
    CGImageRef image = fixture->images[index];
    if (config.width != CGImageGetWidth(image) || config.height != CGImageGetHeight(image) || config.showsCursor) {
        handler(NULL, nil);
        return;
    }
    fixture->callbacks[index] = handler;
    if (fixture->scenario == CapturePartialSubmissionTimeout && fixture->delivered == 2 && index == 0) {
        fixture->now = start + 3 * NSEC_PER_SEC;
    }
}
@end

static void deliver(size_t index) {
    CaptureCompletion callback = fixture->callbacks[index];
    if (!callback) return;
    fixture->callbacks[index] = nil;
    ++fixture->delivered;
    if (index == 1 && (fixture->scenario == CaptureDisplayError ||
        fixture->scenario == CaptureImageWithError)) {
        CGImageRef image = fixture->scenario == CaptureImageWithError ? fixture->images[index] : NULL;
        callback(image, [NSError errorWithDomain:@"fixture" code:42 userInfo:nil]);
    } else if (fixture->scenario == CaptureWarmDisplayTimeout && index == 1 && fixture->delivered > 2) {
        callback(NULL, [NSError errorWithDomain:NSPOSIXErrorDomain code:ETIMEDOUT userInfo:nil]);
    } else {
        callback(fixture->images[index], nil);
    }
}

static dispatch_time_t fixture_time(dispatch_time_t when, int64_t delta) {
    return (when == DISPATCH_TIME_NOW ? fixture->now : when) + delta;
}

static long fixture_signal(dispatch_semaphore_t done) {
    if (fixture->scenario == CaptureLateSignal) {
        fixture->afterWait = ^{ dispatch_semaphore_signal(done); };
        return 0;
    }
    return dispatch_semaphore_signal(done);
}

static void deliver_concurrently(void) {
    Fixture *state = fixture;
    dispatch_group_t group = dispatch_group_create();
    dispatch_group_t ready = dispatch_group_create();
    dispatch_group_enter(ready);
    dispatch_group_enter(ready);
    state->now = start + onTime;
    for (size_t i = 0; i < 2; ++i) {
        CaptureCompletion callback = state->callbacks[i];
        state->callbacks[i] = nil;
        ++state->delivered;
        dispatch_group_async(group, dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
            fixture = state;
            dispatch_group_leave(ready);
            dispatch_group_wait(ready, DISPATCH_TIME_FOREVER);
            callback(state->images[i], nil);
            fixture = NULL;
        });
    }
    dispatch_group_wait(group, DISPATCH_TIME_FOREVER);
}

static void run_newer_capture(uint32_t scenario);

static bool tests_restore(uint32_t scenario) {
    return scenario == CaptureRestoreAfterEviction || scenario == CaptureRestorePartialAfterEviction ||
        scenario == CaptureSkipRestoreAfterHudChange || scenario == CaptureSkipRestoreAfterReplacement ||
        scenario == CaptureSkipRestoreAfterNewerFailure;
}

// A fresh capture budget would admit the late image.
static long fixture_wait(dispatch_semaphore_t done, dispatch_time_t deadline) {
    if (dispatch_semaphore_wait(done, DISPATCH_TIME_NOW) == 0) return 0;
    size_t displays = (fixture->scenario == CaptureSingleDisplay || fixture->scenario == CaptureScaledDisplay) ? 1 : 2;
    if (fixture->callbacks[0] && (displays == 1 || fixture->callbacks[1])) {
        if (fixture->pauseBeforeDelivery) fixture->pauseBeforeDelivery();
        if (fixture->delivered >= 2 && tests_restore(fixture->scenario)) {
            // Let the older batch time out after the newer batch starts.
        } else if (fixture->scenario == CaptureConcurrent) {
            deliver_concurrently();
            if (dispatch_semaphore_wait(done, DISPATCH_TIME_NOW) == 0) return 0;
        } else if (fixture->delivered >= 2 &&
            (fixture->scenario == CaptureOlderTimeoutAfterReuse ||
             fixture->scenario == CaptureOlderTimeoutAfterPartialReuse)) {
            run_newer_capture(fixture->scenario == CaptureOlderTimeoutAfterPartialReuse
                ? CaptureLateImage : CaptureSuccess);
        } else {
            int lateIndex = fixture->scenario == CaptureLateImage ? 1 : -1;
            if (fixture->delivered >= 2) {
                if (fixture->scenario == CaptureWarmTimeout) lateIndex = 1;
                if (fixture->scenario == CaptureWarmReverseTimeout) lateIndex = 0;
            }
            bool atDeadline = fixture->scenario == CaptureAtDeadline;
            bool forward = lateIndex == 1 || fixture->scenario == CaptureDisplayError ||
                fixture->scenario == CaptureImageWithError || atDeadline;
            for (size_t order = 0; order < displays; ++order) {
                size_t index = forward ? order : displays - 1 - order;
                dispatch_time_t ready = atDeadline && index == 1
                    ? deadline : start + ((int)index == lateIndex ? late : onTime);
                if (ready > deadline || (ready == deadline && !atDeadline)) break;
                fixture->now = ready;
                deliver(index);
                if (dispatch_semaphore_wait(done, DISPATCH_TIME_NOW) == 0) return 0;
            }
        }
    }
    fixture->now = deadline;
    fixture->stats->waitTimedOut = 1;
    return 1;
}

static bool fixture_window_retired(uint64_t generation, uint32_t id) {
    return fixture->scenario == CaptureRetiredPanel && fixture->delivered == 2 &&
        generation == 0 && id == 3;
}

// Compile the production bridge with scripted ScreenCaptureKit and a virtual clock.
#define SCDisplay FixtureDisplay
#define SCWindow FixtureWindow
#define SCShareableContent FixtureContent
#define SCContentFilter FixtureFilter
#define SCStreamConfiguration FixtureConfiguration
#define SCScreenshotManager FixtureManager
#define DDFilterEntry DDFixtureFilterEntry
#define DDCaptureBatch DDFixtureCaptureBatch
#define dd_has_screenshots dd_fixture_has_screenshots
#define dd_screenshots dd_fixture_screenshots
#define dd_screenshots_idle dd_fixture_screenshots_idle
#define dd_hud_window_retired fixture_window_retired
#define dd_hud_filter_current fixture_hud_filter_current
#define dispatch_time fixture_time
#define dispatch_semaphore_wait fixture_wait
#define dispatch_semaphore_signal fixture_signal
#include "../../src/desktop/macos/screenshot.m"
#undef dispatch_semaphore_wait
#undef dispatch_semaphore_signal

bool fixture_hud_filter_current(DDFilterKey key) {
    if (fixture->scenario == CaptureSkipStalePublication && fixture->delivered == 2) return false;
    return !fixture->hudGeneration || key.generation == *fixture->hudGeneration;
}

bool dd_test_filter_orders_uses_by_batch(void) {
    DDFixtureFilterEntry *entry = [DDFixtureFilterEntry new];
    [entry recordSuccessForBatch:3];
    [entry recordSuccessForBatch:1];
    return ![entry invalidateForFailureOfBatch:2] && [entry invalidateForFailureOfBatch:4] &&
        ![entry recordSuccessForBatch:3] && [entry recordSuccessForBatch:5] && [entry lastUseSucceeded];
}

static int64_t capture_with_fixture(Fixture *state, const uint32_t *ids, size_t count) {
    Fixture *previous = fixture;
    DDScreenshot screens[2] = {0};
    for (size_t i = 0; i < 2; ++i) {
        screens[i].display = (uint32_t)i + 1;
        screens[i].width = (uint32_t)CGImageGetWidth(state->images[i]);
        screens[i].height = (uint32_t)CGImageGetHeight(state->images[i]);
    }
    uint32_t failure = 0;
    fixture = state;
    int64_t status = dd_fixture_screenshots(screens, 2, ids, count, 0, &failure);
    state->now = start + late;
    for (size_t i = 0; i < 2; ++i) {
        deliver(i);
        if (screens[i].image) CGImageRelease(screens[i].image);
    }
    fixture = previous;
    return status;
}

static void run_newer_capture(uint32_t scenario) {
    Fixture *older = fixture;
    Fixture newer = {
        .stats = older->stats,
        .images = older->images,
        .now = start,
        .scenario = scenario,
    };
    const uint32_t ids[] = {1, 2};
    older->stats->newerStatus = capture_with_fixture(&newer, ids, 2);
}

static int64_t run_eviction_then_success(DDScreenshot *screens, const uint32_t *ids, size_t count) {
    Fixture *older = fixture;
    dispatch_group_t group = dispatch_group_create();
    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    dispatch_semaphore_t resume = dispatch_semaphore_create(0);
    __block CaptureStats newerStats = {0};
    __block int64_t newerStatus = EIO;
    __block int64_t newestStatus = EIO;
    __block uint64_t hudGeneration = 0;
    older->pauseBeforeDelivery = ^{
        dispatch_group_async(group, dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
            dispatch_block_t pause = ^{
                dispatch_semaphore_signal(ready);
                dispatch_semaphore_wait(resume, DISPATCH_TIME_FOREVER);
            };
            Fixture newer = {
                .stats = &newerStats,
                .images = older->images,
                .now = start,
                .scenario = older->scenario == CaptureRestorePartialAfterEviction
                    ? CaptureLateImage : CaptureSuccess,
                .hudGeneration = &hudGeneration,
                .pauseBeforeDelivery = pause,
            };
            if (older->scenario == CaptureSkipRestoreAfterNewerFailure) {
                newer.pauseBeforeDelivery = ^{
                    // Fail the newest batch after eviction and before the middle batch completes.
                    Fixture newest = {
                        .stats = &newerStats,
                        .images = older->images,
                        .now = start,
                        .scenario = CaptureDisplayError,
                        .pauseBeforeDelivery = pause,
                    };
                    newestStatus = capture_with_fixture(&newest, ids, count);
                };
            }
            newerStatus = capture_with_fixture(&newer, ids, count);
            dispatch_semaphore_signal(ready);
        });
        dispatch_semaphore_wait(ready, DISPATCH_TIME_FOREVER);
    };
    int64_t status = dd_fixture_screenshots(screens, 2, ids, count, 0, &older->stats->failure);
    if (older->scenario == CaptureSkipRestoreAfterHudChange) ++hudGeneration;
    if (older->scenario == CaptureSkipRestoreAfterReplacement) {
        run_newer_capture(CaptureSuccess);
        run_newer_capture(CaptureLateImage);
    }
    dispatch_semaphore_signal(resume);
    dispatch_group_wait(group, DISPATCH_TIME_FOREVER);
    older->stats->newerStatus = newerStatus;
    older->stats->newestStatus = newestStatus;
    older->stats->lookups += newerStats.lookups;
    older->stats->starts += newerStats.starts;
    return status;
}

int64_t dd_test_capture(DDScreenshot *screens, const CGImageRef *images, const uint32_t *ids,
                        size_t count, uint32_t scenario, CaptureStats *stats) {
    @synchronized ([FixtureManager class]) {
        @autoreleasepool {
            filters = nil;
            evictedFilters = nil;
            *stats = (CaptureStats){0};
            Fixture state = {.stats = stats, .images = images, .now = start, .scenario = scenario};
            fixture = &state;
            uint64_t generation = scenario == CaptureStaleCacheLookup ? 1 : 0;
            size_t displays = (scenario == CaptureSingleDisplay || scenario == CaptureScaledDisplay) ? 1 : 2;
            int64_t status = dd_fixture_screenshots(screens, displays, ids, count, generation, &stats->failure);
            bool partialCache = scenario == CaptureRetiredPanel || scenario == CapturePartialLookupTimeout ||
                scenario == CaptureMissingDisplay || scenario == CaptureLookupError ||
                scenario == CaptureMissingContent;
            if (partialCache) {
                [filters removeObjectForKey:@2];
            }
            if (!status && tests_restore(scenario)) {
                for (size_t i = 0; i < 2; ++i) {
                    CGImageRelease(screens[i].image);
                    screens[i].image = NULL;
                }
                state.now = start;
                status = run_eviction_then_success(screens, ids, count);
            } else if (partialCache || scenario == CaptureHidePanel ||
                scenario == CaptureMissingPanel || scenario == CaptureStaleCacheLookup ||
                scenario == CaptureWarmTimeout || scenario == CaptureWarmReverseTimeout ||
                scenario == CaptureWarmDisplayTimeout || scenario == CapturePartialSubmissionTimeout ||
                scenario == CaptureOlderTimeoutAfterReuse ||
                scenario == CaptureOlderTimeoutAfterPartialReuse) {
                const uint32_t visible[] = {1, 2, 3};
                size_t steps = scenario == CaptureHidePanel || scenario == CaptureStaleCacheLookup ? 2 : 1;
                for (size_t step = 0; step < steps && !status; ++step) {
                    for (size_t i = 0; i < 2; ++i) {
                        CGImageRelease(screens[i].image);
                        screens[i].image = NULL;
                    }
                    if (scenario == CaptureMissingPanel) ++generation;
                    if (scenario == CaptureStaleCacheLookup) generation = step;
                    state.now = start;
                    size_t active = scenario == CaptureHidePanel ? (step ? 0 : 2) : count;
                    if (scenario == CaptureMissingPanel) active = 3;
                    status = dd_fixture_screenshots(screens, 2, visible, active, generation, &stats->failure);
                }
            }
            stats->completed = state.delivered;
            stats->idleBeforeLate = dd_fixture_screenshots_idle();
            // Deferred callbacks and signals can outlive the caller's wait.
            state.now = start + late;
            if (state.afterWait) {
                state.afterWait();
                ++stats->late;
            }
            deliver(0);
            deliver(1);
            stats->late += state.delivered - stats->completed;
            stats->idleAfterLate = dd_fixture_screenshots_idle();
            stats->cachedDisplays = (filters[@1] ? 1 : 0) | (filters[@2] ? 2 : 0);
            filters = nil;
            evictedFilters = nil;
            fixture = NULL;
            return status;
        }
    }
}

// Feed actual Quartz dictionary keys into window_in_list. Give the preview,
// menu and dialog the same tiny alpha so opacity cannot distinguish them.
CFDictionaryRef dd_test_anchor_window(uint32_t kind) {
    NSString *name = @[@"Document", @"Cursor", @"Drag Preview", @"Menu", @"Dialog", @"", @"", @""][kind];
    NSString *owner = kind == 1 ? @"Window Server" : @"WKWebView";
    int layer = kind == 0 ? 0 : (kind == 1 ? CGWindowLevelForKey(kCGCursorWindowLevelKey) : 25);
    NSDictionary *bounds = CFBridgingRelease(CGRectCreateDictionaryRepresentation(CGRectMake(0, 0, 40, 40)));
    pid_t pid = NSProcessInfo.processInfo.processIdentifier;
    return (__bridge_retained CFDictionaryRef)@{
        (__bridge NSString *)kCGWindowName: name,
        (__bridge NSString *)kCGWindowOwnerName: owner,
        (__bridge NSString *)kCGWindowOwnerPID: @(kind == 6 ? pid : pid + 1),
        (__bridge NSString *)kCGWindowLayer: @(layer),
        (__bridge NSString *)kCGWindowAlpha: kind == 7 ? (id)@"0" : @(kind == 0 ? 1.0 : kind >= 5 ? 0.0 : 0.001),
        (__bridge NSString *)kCGWindowNumber: @(100 + kind),
        (__bridge NSString *)kCGWindowBounds: bounds
    };
}

// Recompile the resident owner with a scripted producer. The sample queue,
// lifecycle, host-tick barrier, CVPixelBuffer and destination are real.
#undef dispatch_time
#undef SCShareableContent
#undef SCContentFilter
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>

#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunguarded-availability-new"
@interface FixtureStreamContent : NSObject
@property NSArray<FixtureDisplay *> *displays;
@property NSArray<FixtureWindow *> *windows;
@end
@implementation FixtureStreamContent
+ (void)getShareableContentExcludingDesktopWindows:(BOOL)exclude onScreenWindowsOnly:(BOOL)onScreen
    completionHandler:(void (^)(FixtureStreamContent *, NSError *))handler {
    FixtureStreamContent *content = [FixtureStreamContent new];
    FixtureDisplay *display = [FixtureDisplay new];
    display.displayID = 1;
    FixtureWindow *window = [FixtureWindow new];
    window.windowID = 7;
    content.displays = @[display];
    content.windows = @[window];
    handler(content, nil);
}
@end

@interface FixtureStreamFilter : NSObject
@end
@implementation FixtureStreamFilter
- (instancetype)initWithDisplay:(FixtureDisplay *)display excludingWindows:(NSArray<FixtureWindow *> *)windows {
    if (display.displayID != 1 || windows.count != 1 || windows.firstObject.windowID != 7) return nil;
    return [super init];
}
@end

@protocol FixtureStreamDelegate <NSObject>
@end
@protocol FixtureStreamOutput <NSObject>
@end
@interface FixtureStream : NSObject
@end

static FixtureStream *producer;
static unsigned streamStarts, streamStops, streamRemovals;
static BOOL deferStart, deferStop;
static void (^pendingStart)(NSError *), (^pendingStop)(NSError *);
static dispatch_block_t beforeReadWait, afterRemoval;

@implementation FixtureStream
- (instancetype)initWithFilter:(FixtureStreamFilter *)filter configuration:(FixtureConfiguration *)config
                      delegate:(id)delegate {
    if (!filter || !delegate || config.width != 2 || config.height != 2 || config.showsCursor ||
        config.pixelFormat != kCVPixelFormatType_32BGRA) return nil;
    if ((self = [super init])) producer = self;
    return self;
}
- (BOOL)addStreamOutput:(id)output type:(SCStreamOutputType)type
     sampleHandlerQueue:(dispatch_queue_t)queue error:(NSError **)error {
    return output && queue && type == SCStreamOutputTypeScreen;
}
- (BOOL)removeStreamOutput:(id)output type:(SCStreamOutputType)type error:(NSError **)error {
    ++streamRemovals;
    if (afterRemoval) afterRemoval();
    return YES;
}
- (void)startCaptureWithCompletionHandler:(void (^)(NSError *))completion {
    ++streamStarts;
    if (deferStart) pendingStart = completion;
    else completion(nil);
}
- (void)stopCaptureWithCompletionHandler:(void (^)(NSError *))completion {
    ++streamStops;
    if (deferStop) pendingStop = completion;
    else completion(nil);
}
@end

static long observation_wait(dispatch_semaphore_t ready, dispatch_time_t deadline) {
    dispatch_block_t deliver = beforeReadWait;
    beforeReadWait = nil;
    if (deliver) deliver();
    return dispatch_semaphore_wait(ready, deadline);
}

#define SCShareableContent FixtureStreamContent
#define SCContentFilter FixtureStreamFilter
#define SCStream FixtureStream
#define SCStreamDelegate FixtureStreamDelegate
#define SCStreamOutput FixtureStreamOutput
#define DDObservation DDFixtureObservation
#define dd_observation_create dd_fixture_observation_create
#define dd_observation_release dd_fixture_observation_release
#define dd_observation_retire dd_fixture_observation_retire
#define dd_observation_idle dd_fixture_observation_idle
#define dd_observation_read dd_fixture_observation_read
#define dd_observation_current fixture_observation_current
#define dispatch_semaphore_wait observation_wait
#include "../../src/desktop/macos/observation_stream.m"
#undef dispatch_semaphore_wait

bool fixture_observation_current(DDObservationKey key) {
    return key.generation == 1;
}

static bool observation_samples(DDObservation *owner) {
    uint8_t padded[32] = {3, 2, 1, 255, 6, 5, 4, 255, [16] = 9, 8, 7, 255, 12, 11, 10, 255};
    CVPixelBufferRef pixels = NULL;
    CMVideoFormatDescriptionRef format = NULL;
    CMSampleBufferRef sample = NULL;
    CMSampleTimingInfo timing = {kCMTimeInvalid, kCMTimeZero, kCMTimeInvalid};
    bool ok = CVPixelBufferCreateWithBytes(NULL, 2, 2, kCVPixelFormatType_32BGRA, padded, 16,
        NULL, NULL, NULL, &pixels) == kCVReturnSuccess &&
        CMVideoFormatDescriptionCreateForImageBuffer(NULL, pixels, &format) == noErr &&
        CMSampleBufferCreateReadyWithImageBuffer(NULL, pixels, format, &timing, &sample) == noErr;
    if (ok) {
        NSArray *items = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, true);
        NSMutableDictionary *info = items.firstObject;
        info[SCStreamFrameInfoStatus] = @(SCFrameStatusComplete);
        for (NSNumber *bad in @[@(owner->barrier - 1), @(UINT64_MAX)]) {
            info[SCStreamFrameInfoDisplayTime] = bad;
            [owner stream:producer didOutputSampleBuffer:sample ofType:SCStreamOutputTypeScreen];
            ok &= owner->destination != NULL;
        }
        info[SCStreamFrameInfoDisplayTime] = @(owner->barrier);
        info[SCStreamFrameInfoStatus] = @(SCFrameStatusIdle);
        [owner stream:producer didOutputSampleBuffer:sample ofType:SCStreamOutputTypeScreen];
        ok &= owner->destination != NULL;
        info[SCStreamFrameInfoStatus] = @(SCFrameStatusComplete);
        [owner stream:producer didOutputSampleBuffer:sample ofType:SCStreamOutputTypeScreen];
    }
    if (sample) CFRelease(sample);
    if (format) CFRelease(format);
    if (pixels) CFRelease(pixels);
    return ok;
}

#define STREAM_CHECK(condition) do { if (!(condition)) return __LINE__; } while (0)
static int test_resident_owner(void) {
    __attribute__((objc_precise_lifetime)) DDObservation *owner = [DDObservation new];
    void *handle = (__bridge void *)owner;
    DDObservationKey key = {.generation = 1, .display = 1, .ids = {7}};
    uint8_t rgba[16] = {0};
    const uint8_t expected[] = {1,2,3,255, 4,5,6,255, 7,8,9,255, 10,11,12,255};
    streamStarts = streamStops = streamRemovals = 0;
    deferStart = deferStop = NO;
    STREAM_CHECK(dd_observation_read(handle, key, 2, 2, 0, NULL) == 0);
    STREAM_CHECK(!streamStarts && dd_observation_idle(handle));
    STREAM_CHECK(dd_observation_fits(2048, 2048, 8192));
    STREAM_CHECK(!dd_observation_fits(2048, 2048, 8193));
    STREAM_CHECK(!fresh_frame(@{SCStreamFrameInfoStatus: @(SCFrameStatusComplete)}, 71, 79));
    DDObservationKey missing = key;
    missing.ids[1] = 8;
    STREAM_CHECK(dd_observation_read(handle, missing, 2, 2, 10, rgba) == ENOENT);
    STREAM_CHECK(!streamStarts);

    // Hold start and stop completions independently across a handoff.
    deferStart = deferStop = YES;
    beforeReadWait = ^{
        dispatch_sync(owner->queue, ^{});
        dd_observation_retire(handle);
    };
    STREAM_CHECK(dd_observation_read(handle, key, 2, 2, 10, rgba) == ECANCELED);
    STREAM_CHECK(pendingStart && !streamStops && !dd_observation_idle(handle));
    pendingStart(nil);
    pendingStart = nil;
    dispatch_sync(owner->queue, ^{});
    STREAM_CHECK(pendingStop && streamStops == 1 && !dd_observation_idle(handle));
    __block bool sampleDrained = false;
    afterRemoval = ^{
        dispatch_async(owner->queue, ^{
            [owner stream:producer didOutputSampleBuffer:NULL ofType:SCStreamOutputTypeScreen];
            sampleDrained = !dd_observation_idle(handle) && !owner->destination;
        });
    };
    pendingStop(nil);
    pendingStop = nil;
    STREAM_CHECK(!dispatch_group_wait(owner->callbacks, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)));
    afterRemoval = nil;
    STREAM_CHECK(streamRemovals == 1 && sampleDrained && dd_observation_idle(handle));

    // First request can get a sample before the start acknowledgement.
    // Second request uses the same producer, with a fresh tick barrier.
    deferStop = NO;
    for (unsigned i = 0; i < 2; ++i) {
        __block bool accepted = false;
        beforeReadWait = ^{
            dispatch_sync(owner->queue, ^{
                accepted = observation_samples(owner);
            });
            if (pendingStart) {
                pendingStart(nil);
                pendingStart = nil;
            }
        };
        memset(rgba, 0, sizeof(rgba));
        STREAM_CHECK(dd_observation_read(handle, key, 2, 2, 10, rgba) == 0);
        STREAM_CHECK(accepted && memcmp(expected, rgba, sizeof(rgba)) == 0);
        STREAM_CHECK(streamStarts == 2 && !dd_observation_idle(handle));
    }
    NSError *stop = [NSError errorWithDomain:SCStreamErrorDomain code:SCStreamErrorUserStopped userInfo:nil];
    [owner stream:producer didStopWithError:stop];
    STREAM_CHECK(!dispatch_group_wait(owner->callbacks, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)));
    STREAM_CHECK(streamRemovals == 2 && dd_observation_idle(handle));
    dd_observation_retire(handle);
    STREAM_CHECK(dd_observation_read(handle, key, 2, 2, 10, rgba) == INT64_MIN);
    STREAM_CHECK(dd_observation_read(handle, key, 0, 0, 0, NULL) == INT64_MIN);
    STREAM_CHECK(streamStarts == 2);
    producer = nil;
    return 0;
}
#undef STREAM_CHECK
#pragma clang diagnostic pop

int dd_test_observation_stream(void) {
    @synchronized ([FixtureStream class]) {
        @autoreleasepool {
            if (@available(macOS 12.3, *)) return test_resident_owner();
            return 0;
        }
    }
}
