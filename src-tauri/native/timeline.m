// The always-on capture behind the timeline: one ScreenCaptureKit stream per
// display, encoded only where the screen changed, and one for system audio.
// Rust calls see_timeline_tick every second and owns when and where to record.

#import <AVFoundation/AVFoundation.h>
#import <AppKit/AppKit.h>
#import <AudioToolbox/AudioToolbox.h>
#import <CoreGraphics/CoreGraphics.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <Vision/Vision.h>
#include <unistd.h>

extern NSString *SeeRecognize(VNImageRequestHandler *handler);

typedef void (*SeeSoundCallback)(void *context, const float *samples, uint32_t count, int64_t at_ms);
typedef void (*SeeMovieCallback)(void *context, uint32_t display, const char *path, int64_t at_ms);

// A longer side than this costs disk without making text easier to read.
static const double kLongestSide = 3840;
// A blinking caret, a clock or a spinner. Worth one frame now and then.
static const double kSmallChange = 0.02;
static const double kSmallChangeGap = 5;
// A playing video changes a large area in every frame.
static const double kMotionChange = 0.10;
static const int kMotionFrames = 10;
static const double kMotionGap = 2;
static const double kFragmentSeconds = 5;
static const double kReadGap = 5;
static const double kReadGapAfterSmallChange = 15;
static const double kRetryAfterFailure = 10;

static double Now(void) { return CMTimeGetSeconds(CMClockGetTime(CMClockGetHostTimeClock())); }

static int64_t WallMs(double host) {
    return (int64_t)llround(([NSDate date].timeIntervalSince1970 - (Now() - host)) * 1000);
}

static NSString *StampedName(int64_t at_ms, NSString *what) {
    static NSDateFormatter *format;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        format = [NSDateFormatter new];
        format.locale = [NSLocale localeWithLocaleIdentifier:@"en_US_POSIX"];
        format.dateFormat = @"HHmmssSSS";
    });
    format.timeZone = NSTimeZone.localTimeZone;
    return [NSString stringWithFormat:@"%@-%@", [format stringFromDate:[NSDate dateWithTimeIntervalSince1970:at_ms / 1000.0]], what];
}

static CGSize ModeSize(CGDirectDisplayID display) {
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display);
    if (!mode) return CGSizeZero;
    CGSize size = CGSizeMake(CGDisplayModeGetPixelWidth(mode), CGDisplayModeGetPixelHeight(mode));
    CGDisplayModeRelease(mode);
    return size;
}

@class SeeTimeline;

@interface SeeScreen : NSObject
@property(nonatomic) CGDirectDisplayID display;
@property(nonatomic) CGSize mode;
@property(nonatomic) CGSize size;
@property(nonatomic, strong) SCStream *stream;
@property(nonatomic, strong) AVAssetWriter *writer;
@property(nonatomic, strong) AVAssetWriterInput *input;
@property(nonatomic) CMSampleBufferRef latest;
@property(nonatomic) CMTime lastTime;
@property(nonatomic) double appendedAt;
@property(nonatomic) double pendingGap; // 0 when the latest frame is in the movie
@property(nonatomic) int motion;
@property(nonatomic) BOOL settled;
@property(nonatomic) BOOL changed;
@property(nonatomic) BOOL changedALot;
@property(nonatomic) double readAt;
@end

@implementation SeeScreen
- (void)dealloc {
    if (_latest) CFRelease(_latest);
}
@end

@interface SeeTimeline : NSObject <SCStreamOutput, SCStreamDelegate>
// Everything below is touched only on `queue`, apart from the audio callback.
@property(nonatomic) dispatch_queue_t queue;
@property(nonatomic) dispatch_queue_t soundQueue;
@property(nonatomic) dispatch_group_t finishing;
@property(nonatomic) SeeSoundCallback sound;
@property(nonatomic) SeeMovieCallback movie;
@property(nonatomic) void *context;
@property(nonatomic, copy) NSString *dir;
@property(nonatomic, copy) NSSet<NSString *> *hiddenApps;
@property(nonatomic, strong) NSMutableDictionary<NSNumber *, SeeScreen *> *screens;
@property(nonatomic, strong) SCStream *soundStream;
// Processes the current filters leave out, and when they took effect.
@property(nonatomic, copy) NSSet<NSNumber *> *filtered;
@property(nonatomic) double filteredAt;
@property(nonatomic) BOOL refilter;
@property(nonatomic) BOOL loading;
@property(nonatomic) double retryAt;
@property(nonatomic) BOOL wantScreens;
@property(nonatomic) BOOL wantSound;
@property(nonatomic) BOOL closed;
@property(nonatomic) BOOL stoppedByUser;
@property(nonatomic, copy) NSString *problem;
@end

@implementation SeeTimeline

- (NSArray<NSNumber *> *)liveDisplays {
    CGDirectDisplayID ids[16];
    uint32_t count = 0;
    if (CGGetActiveDisplayList(16, ids, &count) != kCGErrorSuccess) return @[];
    NSMutableArray *live = [NSMutableArray array];
    for (uint32_t i = 0; i < count; i++) {
        if (CGDisplayIsAsleep(ids[i]) || CGDisplayMirrorsDisplay(ids[i]) != kCGNullDirectDisplay) continue;
        [live addObject:@(ids[i])];
    }
    return live;
}

- (void)tick {
    if (self.closed) return;
    NSArray<NSNumber *> *wanted = self.wantScreens ? [self liveDisplays] : @[];
    BOOL missing = NO;
    for (NSNumber *key in self.screens.allKeys) {
        SeeScreen *screen = self.screens[key];
        if (![wanted containsObject:key] || !CGSizeEqualToSize(screen.mode, ModeSize(screen.display))) [self drop:key];
    }
    for (NSNumber *key in wanted) missing |= self.screens[key] == nil;
    if (!self.wantSound && self.soundStream) {
        [self.soundStream stopCaptureWithCompletionHandler:nil];
        self.soundStream = nil;
    }
    missing |= self.wantSound && !self.soundStream && CGMainDisplayID() != kCGNullDirectDisplay;
    for (SeeScreen *screen in self.screens.allValues) [self settle:screen];
    if ((missing || self.refilter) && !self.loading && Now() >= self.retryAt) [self load:wanted];
}

// Frames held back by their gap go in once it has passed. A movie reaches the
// disk a fragment at a time, so a screen that then stays still gets one more
// copy of its last frame, which lets a reader see the ones before it.
- (void)settle:(SeeScreen *)screen {
    double waited = Now() - screen.appendedAt;
    if (screen.pendingGap > 0) {
        if (waited >= screen.pendingGap) [self append:screen at:kCMTimeInvalid];
    } else if (!screen.settled && screen.writer && waited > kFragmentSeconds + 1) {
        [self append:screen at:CMClockGetTime(CMClockGetHostTimeClock())];
        screen.settled = YES;
    }
}

- (void)load:(NSArray<NSNumber *> *)wanted {
    self.loading = YES;
    [SCShareableContent getShareableContentExcludingDesktopWindows:NO
                                               onScreenWindowsOnly:NO
                                                 completionHandler:^(SCShareableContent *content, NSError *error) {
        dispatch_async(self.queue, ^{
            self.loading = NO;
            if (self.closed) return;
            if (!content) {
                [self failed:error];
                return;
            }
            [self reconcile:content wanted:wanted];
        });
    }];
}

- (void)failed:(NSError *)error {
    self.retryAt = Now() + kRetryAfterFailure;
    self.problem = error.localizedDescription ?: @"Screen capture stopped";
    if ([error.domain isEqualToString:SCStreamErrorDomain] && error.code == SCStreamErrorUserStopped) self.stoppedByUser = YES;
}

- (void)reconcile:(SCShareableContent *)content wanted:(NSArray<NSNumber *> *)wanted {
    NSMutableArray<SCRunningApplication *> *apps = [NSMutableArray array];
    NSMutableSet<NSNumber *> *pids = [NSMutableSet set];
    for (SCRunningApplication *app in content.applications) {
        if (app.processID != getpid() && ![self.hiddenApps containsObject:app.bundleIdentifier]) continue;
        [apps addObject:app];
        [pids addObject:@(app.processID)];
    }
    SCContentFilter *(^filterFor)(SCDisplay *) = ^(SCDisplay *display) {
        return [[SCContentFilter alloc] initWithDisplay:display excludingApplications:apps exceptingWindows:@[]];
    };
    if (![pids isEqualToSet:self.filtered ?: [NSSet set]]) {
        // Frames from before every stream took the new filter may still show
        // the app it hides, so none are kept until then.
        self.filteredAt = INFINITY;
        dispatch_group_t updates = dispatch_group_create();
        for (SCDisplay *display in content.displays) {
            SeeScreen *screen = self.screens[@(display.displayID)];
            if (!screen) continue;
            dispatch_group_enter(updates);
            [screen.stream updateContentFilter:filterFor(display) completionHandler:^(NSError *error) {
                if (error) dispatch_async(self.queue, ^{ [self drop:@(screen.display)]; });
                dispatch_group_leave(updates);
            }];
        }
        dispatch_group_notify(updates, self.queue, ^{
            self.filtered = pids;
            self.filteredAt = Now();
        });
    }
    self.refilter = NO;
    for (SCDisplay *display in content.displays) {
        NSNumber *key = @(display.displayID);
        if (self.wantScreens && [wanted containsObject:key] && !self.screens[key]) {
            [self start:display filter:filterFor(display)];
        }
    }
    if (self.wantSound && !self.soundStream && content.displays.count) {
        [self startSound:[[SCContentFilter alloc] initWithDisplay:content.displays.firstObject excludingWindows:@[]]];
    }
}

- (void)start:(SCDisplay *)display filter:(SCContentFilter *)filter {
    SeeScreen *screen = [SeeScreen new];
    screen.display = display.displayID;
    screen.mode = ModeSize(display.displayID);
    double width = display.width * filter.pointPixelScale, height = display.height * filter.pointPixelScale;
    double scale = MIN(1, kLongestSide / MAX(1, MAX(width, height)));
    screen.size = CGSizeMake(MAX(2, 2 * floor(width * scale / 2)), MAX(2, 2 * floor(height * scale / 2)));
    screen.readAt = -INFINITY;
    screen.appendedAt = -INFINITY;

    SCStreamConfiguration *config = [SCStreamConfiguration new];
    config.width = (size_t)screen.size.width;
    config.height = (size_t)screen.size.height;
    config.minimumFrameInterval = CMTimeMake(1, 2);
    config.queueDepth = 6; // the latest frame, one being read, and the encoder's
    config.showsCursor = YES;
    config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    screen.stream = [[SCStream alloc] initWithFilter:filter configuration:config delegate:self];
    NSError *error = nil;
    if (![screen.stream addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:self.queue error:&error]) {
        [self failed:error];
        return;
    }
    self.screens[@(display.displayID)] = screen;
    [screen.stream startCaptureWithCompletionHandler:^(NSError *startError) {
        dispatch_async(self.queue, ^{
            if (startError) [self ended:screen.stream error:startError];
            else self.problem = nil;
        });
    }];
}

// Its own stream, so a display that sleeps or goes away does not take the
// sound with it, and no Core Audio tap has to stay up all day.
- (void)startSound:(SCContentFilter *)filter {
    SCStreamConfiguration *config = [SCStreamConfiguration new];
    config.width = 2;
    config.height = 2;
    config.minimumFrameInterval = CMTimeMake(3600, 1);
    config.capturesAudio = YES;
    config.excludesCurrentProcessAudio = YES;
    config.sampleRate = 16000;
    config.channelCount = 1;
    SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:config delegate:self];
    NSError *error = nil;
    if (![stream addStreamOutput:self type:SCStreamOutputTypeAudio sampleHandlerQueue:self.soundQueue error:&error]) {
        [self failed:error];
        return;
    }
    self.soundStream = stream;
    [stream startCaptureWithCompletionHandler:^(NSError *startError) {
        if (startError) dispatch_async(self.queue, ^{ [self ended:stream error:startError]; });
    }];
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    dispatch_async(self.queue, ^{ [self ended:stream error:error]; });
}

- (void)ended:(SCStream *)stream error:(NSError *)error {
    if (stream == self.soundStream) {
        self.soundStream = nil;
        [self failed:error];
        return;
    }
    for (NSNumber *key in self.screens.allKeys) {
        if (self.screens[key].stream != stream) continue;
        [self drop:key];
        [self failed:error];
    }
}

- (void)drop:(NSNumber *)key {
    SeeScreen *screen = self.screens[key];
    if (!screen) return;
    [self finish:screen];
    [screen.stream stopCaptureWithCompletionHandler:nil];
    [self.screens removeObjectForKey:key];
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample ofType:(SCStreamOutputType)type {
    if (!CMSampleBufferIsValid(sample)) return;
    if (type == SCStreamOutputTypeAudio) {
        if (!self.sound) return;
        AudioBufferList list;
        CMBlockBufferRef block = NULL;
        if (CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(sample, NULL, &list, sizeof list, NULL, NULL, 0, &block) == noErr) {
            double at = CMTimeGetSeconds(CMSampleBufferGetPresentationTimeStamp(sample));
            self.sound(self.context, list.mBuffers[0].mData, list.mBuffers[0].mDataByteSize / sizeof(float), WallMs(at));
        }
        if (block) CFRelease(block);
        return;
    }
    if (type != SCStreamOutputTypeScreen) return;
    SeeScreen *screen = nil;
    for (SeeScreen *candidate in self.screens.allValues) {
        if (candidate.stream == stream) screen = candidate;
    }
    NSDictionary *info = ((__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false)).firstObject;
    if (!screen || [info[SCStreamFrameInfoStatus] intValue] != SCFrameStatusComplete) return;
    CMTime time = CMSampleBufferGetPresentationTimeStamp(sample);
    if (CMTimeGetSeconds(time) < self.filteredAt) return;
    if ([self showsHiddenApp]) {
        self.refilter = YES;
        [self tick];
        return;
    }

    double area = 0;
    for (NSDictionary *rect in info[SCStreamFrameInfoDirtyRects]) {
        CGRect dirty;
        if (CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)rect, &dirty)) area += dirty.size.width * dirty.size.height;
    }
    double share = area / (screen.size.width * screen.size.height);
    BOOL first = screen.latest == NULL;
    screen.motion = share >= kMotionChange ? screen.motion + 1 : 0;
    screen.changed = YES;
    screen.changedALot |= first || share >= kSmallChange;
    if (screen.latest) CFRelease(screen.latest);
    screen.latest = (CMSampleBufferRef)CFRetain(sample);
    screen.settled = NO;

    double gap = share < kSmallChange ? kSmallChangeGap : screen.motion > kMotionFrames ? kMotionGap : 0;
    if (screen.pendingGap > 0) gap = MIN(gap, screen.pendingGap);
    screen.pendingGap = MAX(gap, 0.001);
    if (first || Now() - screen.appendedAt >= gap - 0.05) [self append:screen at:kCMTimeInvalid];
}

// An app to hide that has a window up and is not left out of the streams yet.
- (BOOL)showsHiddenApp {
    if (!self.hiddenApps.count) return NO;
    NSMutableSet<NSNumber *> *hidden = [NSMutableSet set];
    for (NSString *bundle in self.hiddenApps) {
        for (NSRunningApplication *app in [NSRunningApplication runningApplicationsWithBundleIdentifier:bundle]) {
            if (![self.filtered containsObject:@(app.processIdentifier)]) [hidden addObject:@(app.processIdentifier)];
        }
    }
    if (!hidden.count) return NO;
    NSArray *windows = CFBridgingRelease(CGWindowListCopyWindowInfo(kCGWindowListOptionOnScreenOnly, kCGNullWindowID));
    for (NSDictionary *window in windows) {
        if ([hidden containsObject:window[(__bridge NSString *)kCGWindowOwnerPID]]) return YES;
    }
    return NO;
}

// Puts the latest frame into the movie, at its own time unless told another.
- (void)append:(SeeScreen *)screen at:(CMTime)time {
    if (!screen.latest) return;
    if (screen.writer && screen.writer.status != AVAssetWriterStatusWriting) [self finish:screen];
    if (!CMTIME_IS_NUMERIC(time)) time = CMSampleBufferGetPresentationTimeStamp(screen.latest);
    if (!screen.writer && ![self open:screen at:time]) return;
    // A frame copied into a new movie carries the time of the copy, which can
    // be later than the capture time of the next frame to arrive.
    if (CMTIME_IS_NUMERIC(screen.lastTime) && CMTimeCompare(time, screen.lastTime) <= 0) {
        time = CMTimeAdd(screen.lastTime, CMTimeMake(1, 1000));
    }
    if (!screen.input.readyForMoreMediaData) {
        screen.pendingGap = MAX(screen.pendingGap, 0.001);
        return;
    }
    CMSampleTimingInfo timing = {kCMTimeInvalid, time, kCMTimeInvalid};
    CMSampleBufferRef frame = NULL;
    if (CMSampleBufferCreateCopyWithNewTiming(kCFAllocatorDefault, screen.latest, 1, &timing, &frame) != noErr) return;
    BOOL appended = [screen.input appendSampleBuffer:frame];
    CFRelease(frame);
    if (!appended) {
        self.problem = screen.writer.error.localizedDescription ?: @"Could not write the screen movie";
        [self finish:screen];
        return;
    }
    screen.lastTime = time;
    screen.appendedAt = Now();
    screen.pendingGap = 0;
}

- (BOOL)open:(SeeScreen *)screen at:(CMTime)time {
    if (!self.dir) return NO;
    int64_t at = WallMs(CMTimeGetSeconds(time));
    NSString *name = StampedName(at, [NSString stringWithFormat:@"screen-%u.mov", screen.display]);
    NSString *path = [self.dir stringByAppendingPathComponent:name];
    NSError *error = nil;
    [NSFileManager.defaultManager createDirectoryAtPath:self.dir withIntermediateDirectories:YES attributes:nil error:nil];
    AVAssetWriter *writer = [AVAssetWriter assetWriterWithURL:[NSURL fileURLWithPath:path] fileType:AVFileTypeQuickTimeMovie error:&error];
    // A movie cut off by a crash still plays up to its last fragment, and an
    // agent can read the current one while it is being written.
    writer.movieFragmentInterval = CMTimeMakeWithSeconds(kFragmentSeconds, 600);
    AVAssetWriterInput *input = [AVAssetWriterInput assetWriterInputWithMediaType:AVMediaTypeVideo outputSettings:@{
        AVVideoCodecKey : AVVideoCodecTypeHEVC,
        AVVideoWidthKey : @(screen.size.width),
        AVVideoHeightKey : @(screen.size.height),
        AVVideoCompressionPropertiesKey : @{
            AVVideoQualityKey : @0.4,
            AVVideoMaxKeyFrameIntervalKey : @600,
            AVVideoMaxKeyFrameIntervalDurationKey : @60,
            AVVideoAllowFrameReorderingKey : @NO,
            AVVideoExpectedSourceFrameRateKey : @2,
        },
    }];
    input.expectsMediaDataInRealTime = YES;
    if (!writer || ![writer canAddInput:input]) {
        self.problem = error.localizedDescription ?: @"Could not create the screen movie";
        return NO;
    }
    [writer addInput:input];
    if (![writer startWriting]) {
        self.problem = writer.error.localizedDescription;
        return NO;
    }
    [writer startSessionAtSourceTime:time];
    screen.writer = writer;
    screen.input = input;
    screen.lastTime = kCMTimeInvalid;
    self.movie(self.context, screen.display, path.fileSystemRepresentation, at);
    return YES;
}

- (void)finish:(SeeScreen *)screen {
    AVAssetWriter *writer = screen.writer;
    AVAssetWriterInput *input = screen.input;
    CMTime last = screen.lastTime;
    screen.writer = nil;
    screen.input = nil;
    screen.lastTime = kCMTimeInvalid;
    if (!writer || writer.status != AVAssetWriterStatusWriting) return;
    if (!CMTIME_IS_NUMERIC(last)) {
        [writer cancelWriting];
        return;
    }
    CMTime now = CMClockGetTime(CMClockGetHostTimeClock());
    [input markAsFinished];
    [writer endSessionAtSourceTime:CMTimeCompare(now, last) > 0 ? now : CMTimeAdd(last, CMTimeMake(1, 2))];
    dispatch_group_enter(self.finishing);
    [writer finishWritingWithCompletionHandler:^{ dispatch_group_leave(self.finishing); }];
}

// Each folder's movies begin with what was on screen then, so a folder can be
// read, or deleted, without the one before it.
- (void)moveTo:(NSString *)dir {
    if ([dir isEqualToString:self.dir]) return;
    self.dir = dir;
    for (SeeScreen *screen in self.screens.allValues) {
        [self finish:screen];
        screen.settled = NO;
        [self append:screen at:CMClockGetTime(CMClockGetHostTimeClock())];
    }
}

- (NSArray *)screensToRead {
    NSMutableArray *due = [NSMutableArray array];
    for (SeeScreen *screen in self.screens.allValues) {
        double gap = screen.changedALot ? kReadGap : kReadGapAfterSmallChange;
        if (!screen.changed || !screen.latest || Now() - screen.readAt < gap) continue;
        CVImageBufferRef image = CMSampleBufferGetImageBuffer(screen.latest);
        if (!image) continue;
        screen.changed = screen.changedALot = NO;
        screen.readAt = Now();
        [due addObject:@{
            @"display" : @(screen.display),
            @"at" : @(WallMs(CMTimeGetSeconds(CMSampleBufferGetPresentationTimeStamp(screen.latest)))),
            @"image" : (__bridge id)image,
        }];
    }
    return due;
}

// The app and title of the front window on a display.
- (NSDictionary *)frontWindowOn:(CGDirectDisplayID)display {
    CGRect bounds = CGDisplayBounds(display);
    NSArray *windows = CFBridgingRelease(CGWindowListCopyWindowInfo(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID));
    for (NSDictionary *window in windows) {
        CGRect frame;
        if ([window[(__bridge NSString *)kCGWindowLayer] intValue] != 0) continue;
        if ([self.filtered containsObject:window[(__bridge NSString *)kCGWindowOwnerPID]]) continue;
        if (!CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)window[(__bridge NSString *)kCGWindowBounds], &frame)) continue;
        if (!CGRectContainsPoint(bounds, CGPointMake(CGRectGetMidX(frame), CGRectGetMidY(frame)))) continue;
        return @{@"app" : window[(__bridge NSString *)kCGWindowOwnerName] ?: @"", @"title" : window[(__bridge NSString *)kCGWindowName] ?: @""};
    }
    return @{@"app" : @"", @"title" : @""};
}

@end

void *see_timeline_open(SeeSoundCallback sound, SeeMovieCallback movie, void *context, const char *hidden_apps) {
    @autoreleasepool {
        SeeTimeline *timeline = [SeeTimeline new];
        dispatch_queue_attr_t quiet = dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_UTILITY, 0);
        timeline.queue = dispatch_queue_create("computer.see.timeline", quiet);
        timeline.soundQueue = dispatch_queue_create("computer.see.timeline.sound", quiet);
        timeline.finishing = dispatch_group_create();
        timeline.sound = sound;
        timeline.movie = movie;
        timeline.context = context;
        timeline.hiddenApps = [NSSet setWithArray:[@(hidden_apps) componentsSeparatedByString:@"\n"]];
        timeline.screens = [NSMutableDictionary dictionary];
        timeline.filteredAt = -INFINITY;
        return (__bridge_retained void *)timeline;
    }
}

void see_timeline_tick(void *handle, const char *dir, bool screens, bool sound) {
    @autoreleasepool {
        SeeTimeline *timeline = (__bridge SeeTimeline *)handle;
        NSString *path = @(dir);
        dispatch_async(timeline.queue, ^{
            timeline.wantScreens = screens;
            timeline.wantSound = sound;
            [timeline moveTo:path];
            [timeline tick];
        });
    }
}

// What the capture is doing, as JSON the caller frees.
char *see_timeline_state(void *handle) {
    @autoreleasepool {
        SeeTimeline *timeline = (__bridge SeeTimeline *)handle;
        __block NSDictionary *state = nil;
        dispatch_sync(timeline.queue, ^{
            state = @{
                @"screens" : @(timeline.screens.count),
                @"sound" : @(timeline.soundStream != nil),
                @"stopped_by_user" : @(timeline.stoppedByUser),
                @"problem" : timeline.problem ?: NSNull.null,
            };
        });
        NSData *json = [NSJSONSerialization dataWithJSONObject:state options:0 error:nil];
        return strdup([[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding].UTF8String);
    }
}

// Reads the text on every display that changed and is due. Blocks for as long
// as Vision takes, and returns JSON the caller frees, or NULL when none was due.
char *see_timeline_read(void *handle) {
    @autoreleasepool {
        SeeTimeline *timeline = (__bridge SeeTimeline *)handle;
        __block NSArray *due = nil;
        dispatch_sync(timeline.queue, ^{ due = [timeline screensToRead]; });
        NSMutableArray *read = [NSMutableArray array];
        for (NSDictionary *screen in due) {
            __block NSDictionary *window = nil;
            dispatch_sync(timeline.queue, ^{ window = [timeline frontWindowOn:[screen[@"display"] unsignedIntValue]]; });
            VNImageRequestHandler *vision = [[VNImageRequestHandler alloc] initWithCVPixelBuffer:(__bridge CVPixelBufferRef)screen[@"image"] options:@{}];
            NSString *text = SeeRecognize(vision);
            if (!text) continue;
            [read addObject:@{@"display" : screen[@"display"], @"at_ms" : screen[@"at"], @"app" : window[@"app"], @"title" : window[@"title"], @"text" : text}];
        }
        if (!read.count) return NULL;
        NSData *json = [NSJSONSerialization dataWithJSONObject:read options:0 error:nil];
        return json ? strdup([[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding].UTF8String) : NULL;
    }
}

// Stops every stream and finishes the movies. No callback runs after it
// returns. The handle stays valid, because a read can still be in Vision.
void see_timeline_close(void *handle) {
    @autoreleasepool {
        SeeTimeline *timeline = (__bridge SeeTimeline *)handle;
        __block SCStream *sound = nil;
        dispatch_sync(timeline.queue, ^{
            timeline.closed = YES;
            sound = timeline.soundStream;
            for (NSNumber *key in timeline.screens.allKeys) [timeline drop:key];
            timeline.soundStream = nil;
        });
        NSError *error = nil;
        if (sound) {
            [sound removeStreamOutput:timeline type:SCStreamOutputTypeAudio error:&error];
            [sound stopCaptureWithCompletionHandler:nil];
        }
        dispatch_sync(timeline.soundQueue, ^{ timeline.sound = NULL; });
        dispatch_group_wait(timeline.finishing, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC));
    }
}

void see_timeline_release(void *handle) { CFBridgingRelease(handle); }

// Leaves the folder out of Time Machine, which would copy it to another disk.
void see_keep_out_of_backups(const char *path) {
    @autoreleasepool {
        NSURL *url = [NSURL fileURLWithFileSystemRepresentation:path isDirectory:YES relativeToURL:nil];
        [url setResourceValue:@YES forKey:NSURLIsExcludedFromBackupKey error:nil];
    }
}

bool see_screen_locked(void) {
    NSDictionary *session = CFBridgingRelease(CGSessionCopyCurrentDictionary());
    return session == nil || [session[@"CGSSessionScreenIsLocked"] boolValue];
}

// 16 kHz mono speech as AAC. 24 kbps is about 11 MB an hour.
int see_write_m4a(const char *path, const float *samples, uint32_t count) {
    @autoreleasepool {
        AudioStreamBasicDescription file = {.mSampleRate = 16000, .mFormatID = kAudioFormatMPEG4AAC, .mChannelsPerFrame = 1};
        AudioStreamBasicDescription client = {
            .mSampleRate = 16000, .mFormatID = kAudioFormatLinearPCM,
            .mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            .mBytesPerPacket = 4, .mFramesPerPacket = 1, .mBytesPerFrame = 4, .mChannelsPerFrame = 1, .mBitsPerChannel = 32,
        };
        NSURL *url = [NSURL fileURLWithFileSystemRepresentation:path isDirectory:NO relativeToURL:nil];
        ExtAudioFileRef out = NULL;
        OSStatus status = ExtAudioFileCreateWithURL((__bridge CFURLRef)url, kAudioFileM4AType, &file, NULL, kAudioFileFlags_EraseFile, &out);
        if (status != noErr) return status;
        status = ExtAudioFileSetProperty(out, kExtAudioFileProperty_ClientDataFormat, sizeof client, &client);
        AudioConverterRef converter = NULL;
        UInt32 size = sizeof converter;
        if (status == noErr && ExtAudioFileGetProperty(out, kExtAudioFileProperty_AudioConverter, &size, &converter) == noErr && converter) {
            UInt32 rate = 24000;
            AudioConverterSetProperty(converter, kAudioConverterEncodeBitRate, sizeof rate, &rate);
            CFArrayRef config = NULL;
            ExtAudioFileSetProperty(out, kExtAudioFileProperty_ConverterConfig, sizeof config, &config);
        }
        for (uint32_t done = 0; status == noErr && done < count;) {
            uint32_t frames = MIN(16000u, count - done);
            AudioBufferList list = {1, {{1, frames * 4, (void *)(samples + done)}}};
            status = ExtAudioFileWrite(out, frames, &list);
            done += frames;
        }
        OSStatus closed = ExtAudioFileDispose(out);
        return status != noErr ? status : closed;
    }
}
