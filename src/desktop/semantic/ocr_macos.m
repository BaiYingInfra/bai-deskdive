// Only the supervised, one-shot helper calls Vision. No screen or AX access.
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <Vision/Vision.h>
#include <math.h>
#include <stdbool.h>
#include <string.h>

size_t dd_vision_ocr(const uint8_t *jpeg, size_t length, uint8_t *output, size_t capacity) {
    @autoreleasepool {
        CGDataProviderRef data = CGDataProviderCreateWithData(NULL, jpeg, length, NULL);
        if (!data) return 0;
        CGImageRef image = CGImageCreateWithJPEGDataProvider(data, NULL, false,
                                                            kCGRenderingIntentDefault);
        CGDataProviderRelease(data);
        if (!image) return 0;
        size_t width = CGImageGetWidth(image), height = CGImageGetHeight(image);
        VNImageRequestHandler *handler = [[VNImageRequestHandler alloc] initWithCGImage:image
                                                                               options:@{}];
        CGImageRelease(image);
        VNRecognizeTextRequest *request = [VNRecognizeTextRequest new];
        request.recognitionLevel = VNRequestTextRecognitionLevelFast;
        request.usesLanguageCorrection = NO;
        if (![handler performRequests:@[request] error:NULL]) return 0;

        NSMutableArray *rows = [NSMutableArray arrayWithCapacity:60];
        BOOL truncated = NO;
        for (VNRecognizedTextObservation *observation in request.results) {
            NSString *text = [observation topCandidates:1].firstObject.string;
            if (![text stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet].length ||
                [text rangeOfCharacterFromSet:NSCharacterSet.controlCharacterSet].location != NSNotFound) continue;
            CGRect box = observation.boundingBox;
            double x = box.origin.x, y = box.origin.y;
            double right = x + box.size.width, top = y + box.size.height;
            // Vision can round an edge just outside the normalized image.
            // Keep the tolerance in sync with Ocr::decode.
            const double tolerance = 1e-6;
            if (!isfinite(x) || !isfinite(y) || !isfinite(right) || !isfinite(top) ||
                x < -tolerance || y < -tolerance || right > 1 + tolerance || top > 1 + tolerance) continue;
            x = fmax(x, 0);
            y = fmax(y, 0);
            right = fmin(right, 1);
            top = fmin(top, 1);
            if (right <= x || top <= y) continue;
            if (rows.count == 60) {
                truncated = YES;
                break;
            }
            [rows addObject:@{@"text": text,
                              @"bounds": @[@(x), @(y), @(right - x), @(top - y)]}];
        }
        NSDictionary *result = @{@"width": @(width), @"height": @(height),
                                 @"rows": rows, @"truncated": @(truncated)};
        NSData *bytes = [NSJSONSerialization dataWithJSONObject:result options:0 error:NULL];
        if (!bytes.length || bytes.length > capacity) return 0;
        memcpy(output, bytes.bytes, bytes.length);
        return bytes.length;
    }
}
