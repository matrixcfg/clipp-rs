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

@implementation CLVideoWriter {
    VTCompressionSessionRef _session;
    VTPixelTransferSessionRef _transfer;
    CVPixelBufferRef _converted;
    uint64_t _convertedSequence;
    int32_t _width, _height, _fps;
    int64_t _index;
    CMTime _origin;
    id _repeat;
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

- (int)encode:(CVPixelBufferRef)image to:(int)fd error:(char *)error {
    BOOL key = _index % _fps == 0;
    NSDictionary *options = key ? @{ (__bridge id)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES } : nil;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    __block id sample;
    __block OSStatus failure;
    CMTime pts = CMTimeMake(_index++, _fps);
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

- (int)writeFrame:(CVPixelBufferRef)image sequence:(uint64_t)sequence
               to:(int)fd error:(char *)error {
    if (_session && !_index) _origin = CMClockGetTime(CMClockGetHostTimeClock());
    if (_repeat) image = (__bridge CVPixelBufferRef)_repeat;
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
        if (sequence != _convertedSequence) {
            if (VTPixelTransferSessionTransferImage(_transfer, image, _converted)) {
                return clipp_failure(error, @"Cannot convert the HDR capture surface");
            }
            _convertedSequence = sequence;
        }
        image = _converted;
    } else if (actual != (_hdr ? kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange :
                                 kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)) {
        return clipp_failure(error, @"ScreenCaptureKit returned an unexpected pixel format");
    }
    if (!_session) return raw_planes(image, _width, _height, _hdr, fd, error);
    int status = [self encode:image to:fd error:error];
    // During a temporary encoder or muxer stall, fill the missed slots with
    // the preceding frame. A newly captured scene must not be backdated into
    // an earlier replay. Retain no extra surface at normal cadence.
    CMTime elapsed = CMTimeSubtract(CMClockGetTime(CMClockGetHostTimeClock()), _origin);
    int64_t due = CMTimeConvertScale(elapsed, _fps, kCMTimeRoundingMethod_RoundTowardZero).value;
    _repeat = due > _index ? (__bridge id)image : nil;
    return status;
}
@end
