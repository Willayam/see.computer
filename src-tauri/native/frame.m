// Frame extraction from a finished recording, called from clip.rs.
//
// The sync AVFoundation APIs are deprecated in favor of async loading, but the
// callers here already run on a worker thread, so blocking is the simple truth.
#import <AVFoundation/AVFoundation.h>
#import <ImageIO/ImageIO.h>

#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"

double sc_clip_duration_seconds(const char *path) {
    @autoreleasepool {
        NSString *file = [NSString stringWithUTF8String:path];
        AVURLAsset *asset = [AVURLAsset URLAssetWithURL:[NSURL fileURLWithPath:file] options:nil];
        CMTime duration = asset.duration;
        if (CMTIME_IS_INVALID(duration) || CMTIME_IS_INDEFINITE(duration)) return -1.0;
        double seconds = CMTimeGetSeconds(duration);
        return seconds >= 0 ? seconds : -1.0;
    }
}

static int frame_jpeg(
    const char *path,
    CMTime requested,
    int max_width,
    int before_ms,
    int after_ms,
    const char *out_path
) {
    @autoreleasepool {
        NSString *file = [NSString stringWithUTF8String:path];
        BOOL preceding = before_ms < 0 && after_ms == 0;
        NSDictionary *options = preceding ? @{AVURLAssetPreferPreciseDurationAndTimingKey: @YES} : nil;
        AVURLAsset *asset = [AVURLAsset URLAssetWithURL:[NSURL fileURLWithPath:file] options:options];
        AVAssetTrack *track = [asset tracksWithMediaType:AVMediaTypeVideo].firstObject;
        if (track == nil) return 1;
        CMTime target = requested;
        if (preceding) {
            // Make the cursor choose the sample, then ask for that frame exactly.
            // MOV edit lists can shift sample timestamps relative to playback time.
            AVAssetTrackSegment *segment = [track segmentForTrackTime:requested];
            if (segment == nil || segment.empty) return 2;
            CMTimeMapping mapping = segment.timeMapping;
            CMTime source = CMTimeMapTimeFromRangeToRange(requested, mapping.target, mapping.source);
            AVSampleCursor *cursor = [track makeSampleCursorWithPresentationTimeStamp:source];
            if (cursor == nil) return 2;
            target = CMTimeMapTimeFromRangeToRange(cursor.presentationTimeStamp, mapping.source, mapping.target);
            if (!CMTIME_IS_NUMERIC(target) || CMTimeCompare(target, requested) > 0) return 2;
            before_ms = 0;
        }
        AVAssetImageGenerator *generator = [[AVAssetImageGenerator alloc] initWithAsset:asset];
        generator.appliesPreferredTrackTransform = YES;
        generator.maximumSize = CGSizeMake(max_width, 0);
        generator.requestedTimeToleranceBefore = before_ms < 0 ? kCMTimePositiveInfinity : CMTimeMake(before_ms, 1000);
        generator.requestedTimeToleranceAfter = CMTimeMake(after_ms, 1000);
        NSError *error = nil;
        CGImageRef image = [generator copyCGImageAtTime:target
                                             actualTime:NULL
                                                  error:&error];
        if (image == NULL) return 2;
        NSURL *out = [NSURL fileURLWithPath:[NSString stringWithUTF8String:out_path]];
        CGImageDestinationRef sink =
            CGImageDestinationCreateWithURL((__bridge CFURLRef)out, CFSTR("public.jpeg"), 1, NULL);
        if (sink == NULL) {
            CGImageRelease(image);
            return 3;
        }
        NSDictionary *jpeg_options =
            @{(__bridge NSString *)kCGImageDestinationLossyCompressionQuality : @0.92};
        CGImageDestinationAddImage(sink, image, (__bridge CFDictionaryRef)jpeg_options);
        bool finished = CGImageDestinationFinalize(sink);
        CFRelease(sink);
        CGImageRelease(image);
        return finished ? 0 : 4;
    }
}

int sc_frame_jpeg(
    const char *path,
    long long at_ms,
    int max_width,
    int tolerance_ms,
    const char *out_path
) {
    return frame_jpeg(path, CMTimeMake(at_ms, 1000), max_width, tolerance_ms, tolerance_ms, out_path);
}

int sc_frame_jpeg_with_tolerances(
    const char *path,
    long long at_ns,
    int max_width,
    int before_ms,
    int after_ms,
    const char *out_path
) {
    return frame_jpeg(path, CMTimeMake(at_ns, 1000000000), max_width, before_ms, after_ms, out_path);
}

#pragma clang diagnostic pop
