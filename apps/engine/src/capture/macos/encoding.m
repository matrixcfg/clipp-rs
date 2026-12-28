#import "capture.h"

// Convert the length-prefixed VideoToolbox access unit to Annex B. Preserve
// the parameter sets from this sample, including HEVC's VPS, at each IDR.
static int write_packet(CMSampleBufferRef sample, BOOL hevc, BOOL forceKey,
                        int fd, char *error) {
    CMFormatDescriptionRef description = CMSampleBufferGetFormatDescription(sample);
    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample);
    if (!description || !block) return clipp_failure(error, @"Empty VideoToolbox sample");
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
    BOOL key = !attachments || !CFArrayGetCount(attachments) ||
        !CFDictionaryContainsKey(CFArrayGetValueAtIndex(attachments, 0),
                                 kCMSampleAttachmentKey_NotSync);
    if (forceKey && !key) return clipp_failure(error, @"VideoToolbox missed a keyframe");

    static const uint8_t prefix[] = { 0, 0, 0, 1 };
    if (key) {
        size_t count = 1;
        for (size_t i = 0; i < count; ++i) {
            const uint8_t *bytes;
            size_t length;
            int header;
            OSStatus status = hevc
                ? CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    description, i, &bytes, &length, &count, &header)
                : CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    description, i, &bytes, &length, &count, &header);
            if (status || header != 4 || !length || !count) {
                return clipp_failure(error, @"Invalid VideoToolbox parameter set");
            }
            int result = clipp_write_all(fd, prefix, sizeof prefix);
            if (!result) result = clipp_write_all(fd, bytes, length);
            if (result) return result;
        }
    }

    size_t size = CMBlockBufferGetDataLength(block);
    NSMutableData *packet = [NSMutableData dataWithLength:size];
    if (!size || CMBlockBufferCopyDataBytes(block, 0, size, packet.mutableBytes)) {
        return clipp_failure(error, @"Could not read the encoded access unit");
    }
    uint8_t *bytes = packet.mutableBytes;
    for (size_t pos = 0; pos < size;) {
        if (size - pos < 4) return clipp_failure(error, @"Truncated video packet");
        uint32_t length;
        memcpy(&length, bytes + pos, 4);
        length = CFSwapInt32BigToHost(length);
        if (!length || length > size - pos - 4) {
            return clipp_failure(error, @"Invalid video packet length");
        }
        memcpy(bytes + pos, prefix, sizeof prefix);
        pos += 4 + length;
    }
    return clipp_write_all(fd, bytes, size);
}

static int raw_planes(CVPixelBufferRef image, size_t width, size_t height,
                      BOOL hdr, int fd, char *error) {
    CVPixelBufferLockFlags flags = kCVPixelBufferLock_ReadOnly;
    if (CVPixelBufferGetPlaneCount(image) != 2 || CVPixelBufferLockBaseAddress(image, flags)) {
        return clipp_failure(error, @"Cannot map captured video planes");
    }
    size_t row = width * (hdr ? 2 : 1);
    int status = 0;
    for (size_t i = 0; i < 2 && !status; ++i) {
        size_t rows = i ? height / 2 : height;
        const uint8_t *bytes = CVPixelBufferGetBaseAddressOfPlane(image, i);
        size_t stride = CVPixelBufferGetBytesPerRowOfPlane(image, i);
        if (!bytes || stride < row || CVPixelBufferGetHeightOfPlane(image, i) < rows) {
            status = clipp_failure(error, @"Invalid captured video stride");
        } else if (row == stride) {
            status = clipp_write_all(fd, bytes, row * rows);
        } else {
            for (size_t y = 0; y < rows && !status; ++y) {
                status = clipp_write_all(fd, bytes + y * stride, row);
            }
        }
    }
    CVPixelBufferUnlockBaseAddress(image, flags);
    return status;
}

typedef struct {
    CMTime origin;
    int64_t index;
    CLVideoFrame held;
    CLVideoFrame pending;
} CLVideoClock;

static CLVideoClock video_clock(CMTime origin, CLVideoFrame first) {
    return (CLVideoClock){ .origin = origin, .held = first };
}

// VideoToolbox must emit one access unit per slot, even if the worker was
// delayed between writes. Use the same slot for surface selection and PTS.
static CLVideoFrame next_frame(CLVideoClock *clock, CLVideoFrame latest, int32_t fps, CMTime *pts) {
    *pts = CMTimeMake(clock->index++, fps);
    CMTime published = CMTimeSubtract(latest.published, clock->origin);
    if (CMTimeCompare(published, *pts) <= 0) {
        clock->held = latest;
        clock->pending = (CLVideoFrame){0};
    } else {
        // If every new delivery is several slots ahead, keep one future
        // frame until its turn. Replacing it on each write can freeze video.
        if (clock->pending.image &&
            CMTimeCompare(CMTimeSubtract(clock->pending.published, clock->origin), *pts) <= 0) {
            clock->held = clock->pending;
            clock->pending = (CLVideoFrame){0};
        }
        if (!clock->pending.image) clock->pending = latest;
    }
    return clock->held;
}

@implementation CLVideoWriter {
    VTCompressionSessionRef _session;
    VTPixelTransferSessionRef _transfer;
    CVPixelBufferRef _converted;
    uint64_t _convertedSequence;
    int32_t _width, _height, _fps;
    CLVideoClock _clock;
    BOOL _hdr, _hevc, _flush;
}

- (void)dealloc {
    if (_session) {
        VTCompressionSessionInvalidate(_session);
        CFRelease(_session);
    }
    if (_transfer) CFRelease(_transfer);
    if (_converted) CVPixelBufferRelease(_converted);
}

- (instancetype)initWithSettings:(NSDictionary *)settings hardware:(BOOL)hardware
                           error:(char *)error {
    if (!(self = [super init])) return nil;
    _width = [settings[@"width"] intValue];
    _height = [settings[@"height"] intValue];
    _fps = [settings[@"fps"] intValue];
    _hdr = [settings[@"hdr"] boolValue];
    _hevc = [settings[@"codec"] isEqualToString:@"hevc"];
    if (!hardware) return self;

    NSDictionary *requirements = @{
        (__bridge id)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: @YES
    };
    CMVideoCodecType codec = _hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264;
    OSStatus status = VTCompressionSessionCreate(
        NULL, _width, _height, codec, (__bridge CFDictionaryRef)requirements, NULL,
        NULL, NULL, NULL, &_session);
    if (status) {
        clipp_failure(error, [NSString stringWithFormat:
            @"No VideoToolbox hardware encoder for this format (%d)", (int)status]);
        return nil;
    }
    CFStringRef profile = _hdr ? kVTProfileLevel_HEVC_Main10_AutoLevel :
        (_hevc ? kVTProfileLevel_HEVC_Main_AutoLevel : kVTProfileLevel_H264_High_AutoLevel);
    NSDictionary *properties = @{
        (__bridge id)kVTCompressionPropertyKey_RealTime: @YES,
        (__bridge id)kVTCompressionPropertyKey_AllowFrameReordering: @NO,
        (__bridge id)kVTCompressionPropertyKey_AverageBitRate: settings[@"bitrate"],
        (__bridge id)kVTCompressionPropertyKey_ProfileLevel: (__bridge id)profile,
        (__bridge id)kVTCompressionPropertyKey_MaxKeyFrameInterval: @(_fps),
        (__bridge id)kVTCompressionPropertyKey_ExpectedFrameRate: @(_fps),
        (__bridge id)kVTCompressionPropertyKey_ColorPrimaries: (__bridge id)(
            _hdr ? kCVImageBufferColorPrimaries_ITU_R_2020 : kCVImageBufferColorPrimaries_ITU_R_709_2),
        (__bridge id)kVTCompressionPropertyKey_TransferFunction: (__bridge id)(
            _hdr ? kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ :
                   kCVImageBufferTransferFunction_ITU_R_709_2),
        (__bridge id)kVTCompressionPropertyKey_YCbCrMatrix: (__bridge id)(
            _hdr ? kCVImageBufferYCbCrMatrix_ITU_R_2020 : kCVImageBufferYCbCrMatrix_ITU_R_709_2)
    };
    status = VTSessionSetProperties(_session, (__bridge CFDictionaryRef)properties);
    // These are optional hints. Some older Intel encoders lack both.
    VTSessionSetProperty(_session, kVTCompressionPropertyKey_MaxFrameDelayCount,
                         (__bridge CFNumberRef)@0);
    if ([settings[@"fast"] boolValue]) {
        VTSessionSetProperty(_session, kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                             kCFBooleanTrue);
    }
    if (!status) status = VTCompressionSessionPrepareToEncodeFrames(_session);
    if (status) {
        clipp_failure(error, [NSString stringWithFormat:
            @"The hardware encoder rejected this configuration (%d)", (int)status]);
        return nil;
    }
    return self;
}

- (int)encode:(CVPixelBufferRef)image at:(CMTime)pts to:(int)fd error:(char *)error {
    BOOL key = pts.value % _fps == 0;
    NSDictionary *options = key ? @{ (__bridge id)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES } : nil;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    __block id sample;
    __block OSStatus failure;
    OSStatus status = VTCompressionSessionEncodeFrameWithOutputHandler(
        _session, image, pts, CMTimeMake(1, _fps), (__bridge CFDictionaryRef)options,
        NULL, ^(OSStatus result, VTEncodeInfoFlags flags, CMSampleBufferRef output) {
            failure = result;
            if (!(flags & kVTEncodeInfo_FrameDropped)) sample = (__bridge id)output;
            dispatch_semaphore_signal(done);
        });
    // A driver with internal lookahead may wait for a later frame even with
    // reordering off. Drain that driver explicitly, without queuing surfaces.
    if (!status && (_flush || dispatch_semaphore_wait(done,
            dispatch_time(DISPATCH_TIME_NOW, 100 * NSEC_PER_MSEC)))) {
        _flush = YES;
        status = VTCompressionSessionCompleteFrames(_session, pts);
        if (!status && !clipp_wait(done, 2)) {
            return clipp_failure(error, @"VideoToolbox stopped producing frames");
        }
    }
    if (status || failure || !sample) {
        return clipp_failure(error, [NSString stringWithFormat:
            @"VideoToolbox could not encode a frame (%d)", (int)(status ?: failure)]);
    }
    return write_packet((__bridge CMSampleBufferRef)sample, _hevc, key, fd, error);
}

- (void)startAt:(CMTime)origin frame:(CLVideoFrame)frame {
    if (_session) _clock = video_clock(origin, frame);
}

- (CLVideoFrame)selectFrame:(CLVideoFrame)latest at:(CMTime *)pts {
    return _session ? next_frame(&_clock, latest, _fps, pts) : latest;
}

- (int)writeFrame:(CLVideoFrame)frame at:(CMTime)pts to:(int)fd error:(char *)error {
    if (!frame.image) return clipp_failure(error, @"Missing previous video frame");
    // Keep the borrowed pixel buffer alive throughout the synchronous write.
    __attribute__((objc_precise_lifetime)) id surface = frame.image;
    CVPixelBufferRef image = (__bridge CVPixelBufferRef)surface;
    if (CVPixelBufferGetWidth(image) != (size_t)_width ||
        CVPixelBufferGetHeight(image) != (size_t)_height) {
        return clipp_failure(error, @"Capture dimensions changed");
    }
    OSType actual = CVPixelBufferGetPixelFormatType(image);
    // ScreenCaptureKit delivers canonical HDR as full-range 4:4:4. Convert
    // once to 10-bit video range in a reusable surface. SDR NV12 goes directly
    // from ScreenCaptureKit to the hardware encoder, without a CPU mapping.
    if (_hdr && actual == kCVPixelFormatType_444YpCbCr10BiPlanarFullRange) {
        if (!_transfer) {
            NSDictionary *attributes = @{ (__bridge id)kCVPixelBufferIOSurfacePropertiesKey: @{} };
            if (VTPixelTransferSessionCreate(NULL, &_transfer) ||
                CVPixelBufferCreate(NULL, _width, _height,
                    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
                    (__bridge CFDictionaryRef)attributes, &_converted)) {
                return clipp_failure(error, @"Cannot allocate HDR conversion surface");
            }
        }
        // Idle captures still emit frames at the recording rate. Reuse
        // the converted pixels until a new screen sample arrives.
        if (frame.sequence != _convertedSequence) {
            if (VTPixelTransferSessionTransferImage(_transfer, image, _converted)) {
                return clipp_failure(error, @"Cannot convert the HDR capture surface");
            }
            _convertedSequence = frame.sequence;
        }
        image = _converted;
    } else if (actual != (_hdr ? kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange :
                                 kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)) {
        return clipp_failure(error, @"ScreenCaptureKit returned an unexpected pixel format");
    }
    if (!_session) return raw_planes(image, _width, _height, _hdr, fd, error);
    return [self encode:image at:pts to:fd error:error];
}
@end

bool clipp_video_timing_fixture(bool blocked) {
    @autoreleasepool {
        id before = [NSObject new], after = [NSObject new];
        CLVideoFrame first = { before, 1, CMTimeMake(990, 1000) };
        CLVideoClock clock = video_clock(CMTimeMake(1000, 1000), first);
        // At 10 FPS either sleep between writes 0 and 1, or start write 1
        // on time and block in the encoder until 420 ms. Scene 3 starts at 400.
        uint64_t prior = blocked ? 2 : 1;
        const struct {
            int published;
            uint64_t latest, expected;
        } writes[] = {
            {-10, 1, 1},
            {blocked ? 100 : 400, blocked ? 2 : 3, prior},
            {400, 3, prior},
            {400, 3, prior},
            {400, 3, 3},
            // Recycled surface, new sequence just after each deadline.
            {501, 4, 3},
            {601, 5, 4},
            {701, 6, 5},
        };
        for (size_t i = 0; i < sizeof writes / sizeof writes[0]; ++i) {
            CLVideoFrame latest = { writes[i].latest < 3 ? before : after, writes[i].latest,
                                    CMTimeMake(1000 + writes[i].published, 1000) };
            CMTime pts;
            CLVideoFrame frame = next_frame(&clock, latest, 10, &pts);
            if (pts.value != (int64_t)i || pts.timescale != 10 ||
                frame.image != (writes[i].expected < 3 ? before : after) ||
                frame.sequence != writes[i].expected) return false;
        }
        return true;
    }
}

bool clipp_first_frame_fixture(int64_t start, int64_t change) {
    @autoreleasepool {
        CLVideoFrame a = { [NSObject new], 1, CMTimeMake(start, NSEC_PER_SEC) };
        CLVideoFrame b = { [NSObject new], 2, CMTimeMake(change, NSEC_PER_SEC) };
        // Suspend either just after reading A for the first write or before
        // that read, when B can already have replaced the latest surface.
        for (int replaced = 0; replaced < 2; ++replaced) {
            CLVideoClock clock = video_clock(CMTimeMake(start, NSEC_PER_SEC), a);
            for (int i = 0; i <= 4; ++i) {
                CMTime pts;
                CLVideoFrame frame = next_frame(&clock, (i || replaced) ? b : a, 10, &pts);
                CLVideoFrame expected = i < 4 ? a : b;
                if (pts.value != i || pts.timescale != 10 ||
                    frame.image != expected.image || frame.sequence != expected.sequence) return false;
            }
        }
        return true;
    }
}

bool clipp_sustained_lag_fixture(void) {
    @autoreleasepool {
        CLVideoFrame first = { [NSObject new], 1, CMTimeMake(0, 10) };
        CLVideoClock clock = video_clock(first.published, first);
        CMTime pts;
        next_frame(&clock, first, 10, &pts);
        // Every write sees a newer surface three slots ahead. At slot four
        // the first deferred update must appear, followed by continued motion.
        int64_t previous = 0;
        for (int i = 1; i <= 19; ++i) {
            CLVideoFrame latest = { [NSObject new], (uint64_t)i + 4, CMTimeMake(i + 3, 10) };
            CLVideoFrame frame = next_frame(&clock, latest, 10, &pts);
            int64_t shown = frame.published.value;
            if (!frame.image || pts.value != i || frame.sequence != (uint64_t)shown + 1 ||
                shown < previous || shown > i || (i >= 4 && i - shown >= 3)) return false;
            previous = shown;
        }
        // Once caught up, immediately prefer an eligible live update.
        CLVideoFrame live = { [NSObject new], 24, CMTimeMake(23, 10) };
        for (int i = 20; i < 23; ++i) next_frame(&clock, live, 10, &pts);
        return next_frame(&clock, live, 10, &pts).image == live.image;
    }
}
