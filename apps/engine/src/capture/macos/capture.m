#import "capture.h"
#import <ImageIO/ImageIO.h>

static SCContentFilter *resolve(uint32_t source, pid_t owner, SCShareableContent **snapshot,
                                char *error) {
    if (!source || owner < 0) {
        clipp_failure(error, @"Choose a display or window");
        return nil;
    }
    if (!CGPreflightScreenCaptureAccess() && !CGRequestScreenCaptureAccess()) {
        clipp_failure(error, @"Allow Screen & System Audio Recording in System Settings > "
                              "Privacy & Security, then relaunch clipp-rs");
        return nil;
    }

    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    __block SCShareableContent *content;
    __block NSError *failure;
    [SCShareableContent getShareableContentExcludingDesktopWindows:YES
                                              onScreenWindowsOnly:NO
                                                completionHandler:^(SCShareableContent *list,
                                                                    NSError *reason) {
        content = list;
        failure = reason;
        dispatch_semaphore_signal(done);
    }];
    if (!clipp_wait(done, 5)) {
        clipp_failure(error, @"ScreenCaptureKit did not return the source list");
        return nil;
    }
    if (!content) {
        clipp_failure(error, failure.localizedDescription);
        return nil;
    }
    if (snapshot) *snapshot = content;
    if (owner) {
        for (SCWindow *window in content.windows) {
            if (window.windowID == source && window.owningApplication.processID == owner) {
                return [[SCContentFilter alloc] initWithDesktopIndependentWindow:window];
            }
        }
        clipp_failure(error, @"The selected window closed. Choose a window again");
        return nil;
    }
    for (SCDisplay *display in content.displays) {
        if (display.displayID == source) {
            return [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
        }
    }
    clipp_failure(error, @"The selected display disconnected. Choose a display again");
    return nil;
}

int64_t clipp_capture_now(void) {
    CMTime now = CMClockGetTime(CMClockGetHostTimeClock());
    return CMTimeConvertScale(now, NSEC_PER_SEC, kCMTimeRoundingMethod_Default).value;
}

@implementation CLScreen {
    CLVideoFrame _latest;
}

// ScreenCaptureKit recycles its surfaces. Publish the buffer, sequence and
// host time together so a writer can identify and date the same delivery.
- (BOOL)publish:(id)image {
    @synchronized (self) {
        BOOL first = _latest.image == nil;
        _latest.image = image;
        ++_latest.sequence;
        _latest.published = CMTimeMake(clipp_capture_now(), NSEC_PER_SEC);
        return first;
    }
}

// Pin the first surface while sampling the epoch shared by the worker,
// audio and VideoToolbox. A later publication cannot replace slot zero.
- (int64_t)startClock {
    @synchronized (self) {
        int64_t origin = clipp_capture_now();
        [_writer startAt:CMTimeMake(origin, NSEC_PER_SEC) frame:_latest];
        return origin;
    }
}

- (CLVideoFrame)snapshot {
    @synchronized (self) {
        return _latest;
    }
}

- (id)latest {
    return [self snapshot].image;
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    self.failure = error.localizedDescription ?: @"Screen sharing stopped";
    dispatch_semaphore_signal(_ready);
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample
        ofType:(SCStreamOutputType)type {
    if (type == SCStreamOutputTypeScreen) [self receiveScreen:sample];
}

- (void)receiveScreen:(CMSampleBufferRef)sample {
    if (!CMSampleBufferIsValid(sample)) return;
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
    if (!attachments || !CFArrayGetCount(attachments)) return;
    NSDictionary *frame = (__bridge NSDictionary *)CFArrayGetValueAtIndex(attachments, 0);
    NSNumber *status = frame[SCStreamFrameInfoStatus];
    if (!status) return;
    if (status.integerValue != SCFrameStatusComplete && status.integerValue != SCFrameStatusStarted) {
        // A static surface may only have one start frame followed by idle
        // notifications. Never treat blanked or suspended sharing as idle.
        if (status.integerValue == SCFrameStatusStopped ||
            status.integerValue == SCFrameStatusBlank ||
            status.integerValue == SCFrameStatusSuspended) {
            self.failure = @"Screen sharing stopped or the source became unavailable";
            dispatch_semaphore_signal(_ready);
        }
        return;
    }
    CVPixelBufferRef image = CMSampleBufferGetImageBuffer(sample);
    if (!image) return;
    if ([self publish:(__bridge id)image]) dispatch_semaphore_signal(_ready);
}

- (void)stop {
    [_audio stop];
    [_stream stopCaptureWithCompletionHandler:nil];
    _stream = nil;
}

- (BOOL)start:(SCContentFilter *)filter error:(char *)error {
    BOOL hdr = [_settings[@"hdr"] boolValue];
    SCStreamConfiguration *config = hdr
        ? [SCStreamConfiguration streamConfigurationWithPreset:
              SCStreamConfigurationPresetCaptureHDRStreamCanonicalDisplay]
        : [SCStreamConfiguration new];
    config.width = [_settings[@"width"] unsignedIntegerValue];
    config.height = [_settings[@"height"] unsignedIntegerValue];
    config.minimumFrameInterval = CMTimeMake(1, [_settings[@"fps"] intValue]);
    // Leave room for another delivery alongside the current, pending and
    // latest surfaces when VideoToolbox is catching up.
    config.queueDepth = [_settings[@"hardware"] boolValue] ? 4 : 3;
    config.scalesToFit = YES;
    config.preservesAspectRatio = YES;
    config.ignoreShadowsSingleWindow = YES;
    config.showsCursor = [_settings[@"cursor"] boolValue];
    config.pixelFormat = hdr ? kCVPixelFormatType_444YpCbCr10BiPlanarFullRange
                             : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    config.colorSpaceName = hdr ? kCGColorSpaceITUR_2100_PQ : kCGColorSpaceITUR_709;
    config.colorMatrix = hdr ? kCVImageBufferYCbCrMatrix_ITU_R_2020
                             : kCVImageBufferYCbCrMatrix_ITU_R_709_2;
    _ready = dispatch_semaphore_create(0);
    _audio = [CLCaptureAudio new];
    if (![_audio configure:config settings:_settings filter:filter error:error]) return NO;
    _stream = [[SCStream alloc] initWithFilter:filter configuration:config delegate:self];
    dispatch_queue_t queue = dispatch_queue_create("clipp.video", DISPATCH_QUEUE_SERIAL);
    NSError *failure = nil;
    if (![_stream addStreamOutput:self type:SCStreamOutputTypeScreen
               sampleHandlerQueue:queue error:&failure]) {
        clipp_failure(error, failure.localizedDescription);
        return NO;
    }
    if (![_audio attach:_stream error:error]) return NO;

    __weak CLScreen *weakSelf = self;
    [_stream startCaptureWithCompletionHandler:^(NSError *reason) {
        if (reason) {
            CLScreen *screen = weakSelf;
            if (screen) {
                screen.failure = reason.localizedDescription;
                dispatch_semaphore_signal(screen.ready);
            }
        }
    }];
    if (!clipp_wait(_ready, 6) || self.failure || !self.latest) {
        clipp_failure(error, self.failure ?: @"The selected source did not provide a frame");
        return NO;
    }
    return YES;
}
@end

void *clipp_capture_open(uint32_t source, pid_t owner, const char *json, char *error) {
    @autoreleasepool {
        SCShareableContent *content = nil;
        SCContentFilter *filter = resolve(source, owner, &content, error);
        if (!filter) return NULL;
        CLScreen *screen = [CLScreen new];
        NSData *bytes = [NSData dataWithBytes:json length:strlen(json)];
        screen.settings = [NSJSONSerialization JSONObjectWithData:bytes options:0 error:NULL];
        if (!screen.settings || ![screen start:filter error:error] ||
            ![screen.audio startTaps:content owner:owner error:error]) {
            [screen stop];
            return NULL;
        }
        return (__bridge_retained void *)screen;
    }
}

void clipp_capture_close(void *context) {
    @autoreleasepool {
        CLScreen *screen = (__bridge_transfer CLScreen *)context;
        [screen stop];
    }
}

bool clipp_capture_encode(void *context, bool hardware, char *error) {
    @autoreleasepool {
        CLScreen *screen = (__bridge CLScreen *)context;
        screen.writer = nil;
        screen.writer = [[CLVideoWriter alloc] initWithSettings:screen.settings
                                                      hardware:hardware error:error];
        return screen.writer != nil;
    }
}

int64_t clipp_capture_start(void *context) {
    @autoreleasepool {
        return [(__bridge CLScreen *)context startClock];
    }
}

int clipp_capture_write(void *context, int fd, char *error) {
    @autoreleasepool {
        CLScreen *screen = (__bridge CLScreen *)context;
        NSString *failure = screen.failure ?: screen.audio.failure;
        if (failure) return clipp_failure(error, failure);
        CLVideoFrame frame = [screen snapshot];
        if (!frame.image) return clipp_failure(error, @"The selected source stopped providing frames");
        // Release an unselected snapshot before the encoder or pipe can block.
        CMTime pts = kCMTimeInvalid;
        frame = [screen.writer selectFrame:frame at:&pts];
        int result = [screen.writer writeFrame:frame at:pts to:fd error:error];
        // Positive values are errno. Only a writer failure (-2) can retry
        // the first frame with a different encoder on this same source.
        return result < 0 ? -2 : result;
    }
}

static size_t png_write(void *info, const void *bytes, size_t count) {
    return clipp_write_all(*(int *)info, bytes, count) ? 0 : count;
}

static bool write_png(CGImageRef frame, int fd) {
    CGDataConsumerCallbacks callbacks = { png_write, NULL };
    CGDataConsumerRef sink = CGDataConsumerCreate(&fd, &callbacks);
    CGImageDestinationRef dest = sink
        ? CGImageDestinationCreateWithDataConsumer(sink, CFSTR("public.png"), 1, NULL) : NULL;
    if (sink) CGDataConsumerRelease(sink);
    if (!dest) return false;
    CGImageDestinationAddImage(dest, frame, NULL);
    bool ok = CGImageDestinationFinalize(dest);
    CFRelease(dest);
    return ok;
}

bool clipp_capture_png(uint32_t source, pid_t owner, int fd, char *error) {
    @autoreleasepool {
        SCContentFilter *filter = resolve(source, owner, NULL, error);
        return filter && clipp_filter_png(filter, fd, error);
    }
}

bool clipp_filter_png(SCContentFilter *filter, int fd, char *error) {
    @autoreleasepool {
        SCStreamConfiguration *config = [SCStreamConfiguration new];
        config.showsCursor = NO;
        config.ignoreShadowsSingleWindow = YES;
        config.width = ceil(filter.contentRect.size.width * filter.pointPixelScale);
        config.height = ceil(filter.contentRect.size.height * filter.pointPixelScale);
        if (!config.width || !config.height || config.width > 16384 || config.height > 16384 ||
            config.width * config.height > 67108864) {
            clipp_failure(error, @"The source has no usable screenshot dimensions");
            return false;
        }
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        __block id frame;
        __block NSError *failure;
        [SCScreenshotManager captureImageWithFilter:filter configuration:config
                               completionHandler:^(CGImageRef image, NSError *reason) {
            frame = (__bridge id)image;
            failure = reason;
            dispatch_semaphore_signal(done);
        }];
        if (!clipp_wait(done, 5)) {
            clipp_failure(error, @"ScreenCaptureKit did not return the screenshot");
            return false;
        }
        if (!frame) {
            clipp_failure(error, failure.localizedDescription);
            return false;
        }
        bool ok = write_png((__bridge CGImageRef)frame, fd);
        if (!ok) clipp_failure(error, @"Could not encode the captured PNG");
        return ok;
    }
}

bool clipp_png_fixture(int fd) {
    @autoreleasepool {
        uint8_t bytes[] = { 255, 0, 0, 255, 0, 0, 255, 255 };
        CGColorSpaceRef rgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        CGContextRef context = CGBitmapContextCreate(bytes, 2, 1, 8, 8, rgb,
            kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big);
        CGColorSpaceRelease(rgb);
        if (!context) return false;
        CGImageRef image = CGBitmapContextCreateImage(context);
        CGContextRelease(context);
        if (!image) return false;
        bool ok = write_png(image, fd);
        CGImageRelease(image);
        return ok;
    }
}

// Linked by the macOS media tests only. No SCStream, permission checks or
// desktop input are involved in producing the padded test surface.
void *clipp_capture_fixture(const char *json) {
    @autoreleasepool {
        CLScreen *screen = [CLScreen new];
        NSData *bytes = [NSData dataWithBytes:json length:strlen(json)];
        screen.settings = [NSJSONSerialization JSONObjectWithData:bytes options:0 error:NULL];
        BOOL hdr = [screen.settings[@"hdr"] boolValue];
        OSType format = hdr ? kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
                            : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
#if defined(__arm64__)
        // Exercise the same full-range 4:4:4 to video-range 4:2:0 transfer
        // as a canonical HDR stream. Intel only tests software P010 input.
        if (hdr) format = kCVPixelFormatType_444YpCbCr10BiPlanarFullRange;
#endif
        size_t width = [screen.settings[@"width"] unsignedIntegerValue];
        size_t height = [screen.settings[@"height"] unsignedIntegerValue];
        NSDictionary *attributes = @{
            (__bridge id)kCVPixelBufferIOSurfacePropertiesKey: @{},
            (__bridge id)kCVPixelBufferBytesPerRowAlignmentKey: @128
        };
        CVPixelBufferRef image;
        if (CVPixelBufferCreate(NULL, width, height, format,
            (__bridge CFDictionaryRef)attributes, &image)) return NULL;
        [screen publish:CFBridgingRelease(image)];
        if (hdr) {
            CVBufferSetAttachment(image, kCVImageBufferColorPrimariesKey,
                                  kCVImageBufferColorPrimaries_ITU_R_2020,
                                  kCVAttachmentMode_ShouldPropagate);
            CVBufferSetAttachment(image, kCVImageBufferTransferFunctionKey,
                                  kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ,
                                  kCVAttachmentMode_ShouldPropagate);
            CVBufferSetAttachment(image, kCVImageBufferYCbCrMatrixKey,
                                  kCVImageBufferYCbCrMatrix_ITU_R_2020,
                                  kCVAttachmentMode_ShouldPropagate);
        }
        if (CVPixelBufferLockBaseAddress(image, 0)) return NULL;
        for (size_t plane = 0; plane < 2; ++plane) {
            uint8_t *base = CVPixelBufferGetBaseAddressOfPlane(image, plane);
            size_t stride = CVPixelBufferGetBytesPerRowOfPlane(image, plane);
            size_t samples = CVPixelBufferGetWidthOfPlane(image, plane) * (plane ? 2 : 1);
            for (size_t y = 0; y < CVPixelBufferGetHeightOfPlane(image, plane); ++y) {
                for (size_t x = 0; x < samples; ++x) {
                    uint8_t value = plane ? 128 : (x < width / 2 ? 48 : 192);
                    if (hdr) ((uint16_t *)base)[x] = (uint16_t)value << 8;
                    else base[x] = value;
                }
                base += stride;
            }
        }
        CVPixelBufferUnlockBaseAddress(image, 0);
        return (__bridge_retained void *)screen;
    }
}

bool clipp_frame_status_fixture(void *context) {
    @autoreleasepool {
        CLScreen *screen = (__bridge CLScreen *)context;
        id surface = screen.latest;
        CVPixelBufferRef image = (__bridge CVPixelBufferRef)surface;
        CMVideoFormatDescriptionRef description;
        if (CMVideoFormatDescriptionCreateForImageBuffer(NULL, image, &description)) return false;
        CMSampleTimingInfo timing = { CMTimeMake(1, 60), kCMTimeZero, kCMTimeInvalid };
        CMSampleBufferRef sample;
        OSStatus result = CMSampleBufferCreateReadyWithImageBuffer(
            NULL, image, description, &timing, &sample);
        CFRelease(description);
        if (result) return false;
        [screen publish:nil];
        screen.ready = dispatch_semaphore_create(0);
        NSArray *attachments = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, true);
        NSMutableDictionary *frame = attachments.firstObject;
        frame[SCStreamFrameInfoStatus] = @(SCFrameStatusStarted);
        [screen receiveScreen:sample];
        CLVideoFrame first = [screen snapshot];
        bool ok = first.image == surface && first.sequence != 0;
        frame[SCStreamFrameInfoStatus] = @(SCFrameStatusIdle);
        [screen receiveScreen:sample];
        CLVideoFrame idle = [screen snapshot];
        ok = ok && idle.image == surface && idle.sequence == first.sequence && !screen.failure;
        // A complete update may contain a recycled buffer at the same address.
        frame[SCStreamFrameInfoStatus] = @(SCFrameStatusComplete);
        [screen receiveScreen:sample];
        CLVideoFrame next = [screen snapshot];
        ok = ok && next.image == surface && next.sequence > idle.sequence;
        for (NSNumber *status in @[@(SCFrameStatusBlank), @(SCFrameStatusSuspended),
                                   @(SCFrameStatusStopped)]) {
            screen.failure = nil;
            frame[SCStreamFrameInfoStatus] = status;
            [screen receiveScreen:sample];
            // A retained surface must never hide source loss from the worker.
            char error[512] = {0};
            ok = ok && screen.failure != nil && clipp_capture_write(context, -1, error) == -1 &&
                 strcmp(error, screen.failure.UTF8String) == 0;
        }
        CFRelease(sample);
        return ok;
    }
}
