#import "capture.h"
#import <AppKit/AppKit.h>

extern bool clipp_record_talk_pressed(uint16_t key);

enum { Rate = 48000, Capacity = Rate / 2 };

int64_t clipp_audio_clock(void) {
    CMTime now = CMClockGetTime(CMClockGetHostTimeClock());
    return CMTimeConvertScale(now, Rate, kCMTimeRoundingMethod_Default).value;
}

// Packets can arrive in bursts and individual applications may be silent.
// Time-stamp the slots so an empty interval never replays old audio.
@interface CLPCM : NSObject
@property(atomic, copy) NSString *failure;
- (void)receive:(CMSampleBufferRef)sample allowed:(BOOL)allowed;
- (void)mix:(float *)stereo count:(size_t)count at:(int64_t)start gain:(float)gain;
@end

@implementation CLPCM {
    AVAudioConverter *_converter;
    AVAudioPCMBuffer *_input, *_output;
    int64_t _next;
    float _stereo[Capacity][2];
    int64_t _stamp[Capacity];
}

- (BOOL)convert:(CMSampleBufferRef)sample {
    CMFormatDescriptionRef description = CMSampleBufferGetFormatDescription(sample);
    const AudioStreamBasicDescription *stream = description
        ? CMAudioFormatDescriptionGetStreamBasicDescription(description) : NULL;
    CMItemCount count = CMSampleBufferGetNumSamples(sample);
    if (!stream || stream->mFormatID != kAudioFormatLinearPCM ||
        stream->mSampleRate < 8000 || stream->mSampleRate > 384000 ||
        count <= 0 || count > stream->mSampleRate / 2) return NO;
    AVAudioFormat *format = _input.format;
    if (!format || memcmp(format.streamDescription, stream, sizeof(*stream))) {
        format = [[AVAudioFormat alloc] initWithStreamDescription:stream];
        if (!format || !format.channelCount) return NO;
        // ScreenCaptureKit normally supplies 48 kHz float stereo, either
        // planar or interleaved. Only other layouts need a conversion pass.
        _converter = nil;
        _input = _output = nil;
        if (format.commonFormat != AVAudioPCMFormatFloat32 ||
            format.sampleRate != Rate || format.channelCount > 2) {
            AVAudioFormat *destination = [[AVAudioFormat alloc]
                initWithCommonFormat:AVAudioPCMFormatFloat32 sampleRate:Rate
                channels:2 interleaved:YES];
            _converter = [[AVAudioConverter alloc] initFromFormat:format toFormat:destination];
            if (!_converter) return NO;
        }
    }
    AVAudioFrameCount frames = (AVAudioFrameCount)count;
    if (_input.frameCapacity < frames) {
        _input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:frames];
    }
    if (!_input) return NO;
    _input.frameLength = frames;
    if (CMSampleBufferCopyPCMDataIntoAudioBufferList(sample, 0, (int32_t)frames,
                                                     _input.mutableAudioBufferList)) return NO;
    if (!_converter) {
        _output = _input;
        return YES;
    }
    AVAudioFrameCount needed = (AVAudioFrameCount)ceil(frames * (double)Rate / stream->mSampleRate) + 128;
    if (_output.frameCapacity < needed) {
        _output = [[AVAudioPCMBuffer alloc] initWithPCMFormat:_converter.outputFormat frameCapacity:needed];
    }
    if (!_output) return NO;
    _output.frameLength = 0;
    __block AVAudioPCMBuffer *pending = _input;
    AVAudioConverterOutputStatus status = [_converter convertToBuffer:_output error:NULL
        withInputFromBlock:^AVAudioBuffer *(AVAudioPacketCount requested,
                                           AVAudioConverterInputStatus *result) {
            (void)requested;
            AVAudioPCMBuffer *buffer = pending;
            pending = nil;
            *result = buffer ? AVAudioConverterInputStatus_HaveData
                             : AVAudioConverterInputStatus_NoDataNow;
            return buffer;
        }];
    return status != AVAudioConverterOutputStatus_Error && _output.frameLength <= Capacity;
}

- (void)receive:(CMSampleBufferRef)sample allowed:(BOOL)allowed {
    if (!allowed) {
        // Gate before conversion and clear the resampler's delayed samples.
        [_converter reset];
        _next = 0;
        return;
    }
    if (!CMSampleBufferDataIsReady(sample) || !CMSampleBufferGetNumSamples(sample)) return;
    int64_t now = clipp_audio_clock();
    if (![self convert:sample]) {
        self.failure = @"Could not convert captured audio to stereo";
        return;
    }
    CMTime pts = CMSampleBufferGetPresentationTimeStamp(sample);
    int64_t start = CMTimeConvertScale(pts, Rate, kCMTimeRoundingMethod_Default).value;
    // Some microphones report a different clock domain or deliver packets
    // after the normal jitter window. Anchor those to arrival, then bridge
    // small conversion/clock rounding gaps without hiding real silences.
    if (!CMTIME_IS_NUMERIC(pts) || start < now - Rate / 25 || start > now + Rate / 25) {
        start = now - _output.frameLength;
    }
    if (_next && llabs(start - _next) <= Rate / 200) start = _next;
    _next = start + _output.frameLength;
    const float *left = _output.floatChannelData[0];
    const float *right = _output.floatChannelData[_output.format.channelCount == 1 ? 0 : 1];
    size_t stride = _output.stride;
    size_t frames = _output.frameLength;
    @synchronized (self) {
        for (size_t i = 0; i < frames; ++i) {
            size_t slot = (start + i) % Capacity;
            _stamp[slot] = start + i;
            _stereo[slot][0] = left[i * stride];
            _stereo[slot][1] = right[i * stride];
        }
    }
}

- (void)mix:(float *)stereo count:(size_t)count at:(int64_t)start gain:(float)gain {
    @synchronized (self) {
        for (size_t i = 0; i < count; ++i) {
            size_t slot = (start + i) % Capacity;
            if (_stamp[slot] == (int64_t)(start + i)) {
                stereo[2 * i] += _stereo[slot][0] * gain;
                stereo[2 * i + 1] += _stereo[slot][1] * gain;
            }
        }
    }
}
@end

// A window filter also restricts its audio. Use a separate audio-only
// output for a requested system mix, or one per selected application to
// preserve independent levels. None of these streams has a video output.
@interface CLAppStream : NSObject <SCStreamOutput, SCStreamDelegate>
@property(nonatomic, strong) SCStream *stream;
@property(nonatomic, strong) CLPCM *pcm;
@property(nonatomic, copy) NSSet<NSNumber *> *pids;
@property(atomic) float gain;
@property(atomic) BOOL started;
- (void)start:(SCContentFilter *)filter;
- (void)stop;
@end

@implementation CLAppStream
- (void)start:(SCContentFilter *)filter {
    _pcm = [CLPCM new];
    SCStreamConfiguration *config = [SCStreamConfiguration new];
    config.width = config.height = 2;
    config.minimumFrameInterval = CMTimeMake(1, 1);
    config.queueDepth = 3;
    config.capturesAudio = YES;
    config.excludesCurrentProcessAudio = YES;
    config.sampleRate = Rate;
    config.channelCount = 2;
    _stream = [[SCStream alloc] initWithFilter:filter configuration:config delegate:self];
    dispatch_queue_t queue = dispatch_queue_create("clipp.application", DISPATCH_QUEUE_SERIAL);
    NSError *failure = nil;
    if (![_stream addStreamOutput:self type:SCStreamOutputTypeAudio
               sampleHandlerQueue:queue error:&failure]) {
        _pcm.failure = failure.localizedDescription ?: @"Could not attach application audio";
        return;
    }
    __weak CLAppStream *weakSelf = self;
    [_stream startCaptureWithCompletionHandler:^(NSError *reason) {
        CLAppStream *tap = weakSelf;
        if (reason) tap.pcm.failure = reason.localizedDescription;
        else tap.started = YES;
    }];
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC), queue, ^{
        CLAppStream *tap = weakSelf;
        if (tap && !tap.started && !tap.pcm.failure) {
            tap.pcm.failure = @"The selected audio stream did not start";
        }
    });
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    _pcm.failure = error.localizedDescription ?: @"System audio sharing stopped";
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample
        ofType:(SCStreamOutputType)type {
    if (type == SCStreamOutputTypeAudio) [_pcm receive:sample allowed:YES];
}

- (void)stop {
    [_stream stopCaptureWithCompletionHandler:nil];
    _stream = nil;
}
@end

static AVCaptureDevice *microphone(NSString *name, char *error) {
    AVCaptureDevice *device = [name isEqualToString:@"default"]
        ? [AVCaptureDevice defaultDeviceWithMediaType:AVMediaTypeAudio]
        : [AVCaptureDevice deviceWithUniqueID:name];
    if (!device.connected || ![device hasMediaType:AVMediaTypeAudio]) {
        clipp_failure(error, @"Selected microphone disconnected. Choose a microphone or turn it off");
        return nil;
    }
    if ([AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio] ==
        AVAuthorizationStatusNotDetermined) {
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio completionHandler:^(BOOL granted) {
            (void)granted;
            dispatch_semaphore_signal(done);
        }];
        clipp_wait(done, 10);
    }
    if ([AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio] !=
        AVAuthorizationStatusAuthorized) {
        clipp_failure(error, @"Allow Microphone in System Settings > Privacy & Security, "
                              "or turn off microphone recording");
        return nil;
    }
    return device;
}

// A burst can contain several packets from before the first observed press.
// Check the original capture time before the mixer can rebase it to arrival.
static BOOL allowTalkPacket(CMTime *pressed, BOOL down, CMTime now, CMTime start) {
    if (!down || !CMTIME_IS_NUMERIC(now)) {
        *pressed = kCMTimeInvalid;
        return NO;
    }
    if (!CMTIME_IS_NUMERIC(*pressed) || pressed->epoch != now.epoch ||
        CMTimeCompare(*pressed, now) > 0) {
        *pressed = now;
        return NO;
    }
    return CMTIME_IS_NUMERIC(start) && start.epoch == now.epoch &&
           CMTimeCompare(start, *pressed) >= 0 && CMTimeCompare(start, now) <= 0;
}

@interface CLCaptureAudio ()
@property(atomic, copy) NSDictionary<NSString *, CLAppStream *> *taps;
@property(atomic, copy) NSString *streamError;
@property(atomic) BOOL stopped;
@end

@implementation CLCaptureAudio {
    CLPCM *_system, *_mic;
    AVCaptureDevice *_device;
    NSDictionary<NSString *, NSNumber *> *_applications;
    NSNumber *_gameVolume;
    NSString *_game;
    dispatch_queue_t _discovery;
    dispatch_source_t _timer;
    BOOL _allAudio;
    CMTime _pressed;
    int64_t _pendingSince;
    uint16_t _talkKey;
}

- (BOOL)configure:(SCStreamConfiguration *)config settings:(NSDictionary *)settings
           filter:(SCContentFilter *)filter error:(char *)error {
    NSString *mic = settings[@"microphone"];
    if (mic.length) {
        _device = microphone(mic, error);
        if (!_device) return NO;
        config.captureMicrophone = YES;
        config.microphoneCaptureDeviceID = _device.uniqueID;
        _mic = [CLPCM new];
        _talkKey = [settings[@"talk"] unsignedShortValue];
    }
    if ([settings[@"system"] boolValue] && filter.style == SCShareableContentStyleDisplay) {
        _system = [CLPCM new];
        config.capturesAudio = YES;
        config.excludesCurrentProcessAudio = YES;
        config.sampleRate = Rate;
        config.channelCount = 2;
    } else {
        _allAudio = [settings[@"system"] boolValue];
        NSMutableDictionary *apps = [NSMutableDictionary dictionary];
        if ([settings[@"applications"] isKindOfClass:NSArray.class]) {
            for (NSDictionary *app in settings[@"applications"]) {
                apps[app[@"executable"]] = app[@"volume"];
            }
        }
        _applications = apps;
        if ([settings[@"gameVolume"] isKindOfClass:NSNumber.class]) {
            _gameVolume = settings[@"gameVolume"];
        }
    }
    return YES;
}

- (BOOL)attach:(SCStream *)screen error:(char *)error {
    dispatch_queue_t queue = dispatch_queue_create("clipp.audio", DISPATCH_QUEUE_SERIAL);
    NSError *failure = nil;
    if ((_mic && ![screen addStreamOutput:self type:SCStreamOutputTypeMicrophone
                       sampleHandlerQueue:queue error:&failure]) ||
        (_system && ![screen addStreamOutput:self type:SCStreamOutputTypeAudio
                          sampleHandlerQueue:queue error:&failure])) {
        clipp_failure(error, failure.localizedDescription);
        return NO;
    }
    if (_allAudio || _applications.count || _gameVolume) {
        _discovery = dispatch_queue_create("clipp.applications", DISPATCH_QUEUE_SERIAL);
        _timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, _discovery);
        dispatch_source_set_timer(_timer, DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC, 100 * NSEC_PER_MSEC);
        __weak CLCaptureAudio *weakSelf = self;
        dispatch_source_set_event_handler(_timer, ^{ [weakSelf refresh]; });
        dispatch_resume(_timer);
    }
    return YES;
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample
        ofType:(SCStreamOutputType)type {
    if (type == SCStreamOutputTypeMicrophone) {
        if (!_device.connected) {
            _mic.failure = @"The selected microphone disconnected";
            return;
        }
        BOOL allowed = YES;
        if (_talkKey) {
            BOOL down = clipp_record_talk_pressed(_talkKey);
            allowed = allowTalkPacket(&_pressed, down, CMClockGetTime(CMClockGetHostTimeClock()),
                                      CMSampleBufferGetPresentationTimeStamp(sample));
        }
        [_mic receive:sample allowed:allowed];
    }
    if (type == SCStreamOutputTypeAudio) [_system receive:sample allowed:YES];
}

- (void)stop {
    self.stopped = YES;
    if (_timer) dispatch_source_cancel(_timer);
    if (_discovery) {
        dispatch_sync(_discovery, ^{
            for (CLAppStream *tap in self.taps.allValues) [tap stop];
            self.taps = nil;
        });
    }
}

- (void)setGamePath:(NSString *)game {
    if (!_gameVolume) return;
    dispatch_async(_discovery, ^{
        if (self->_game == game || [self->_game isEqualToString:game]) return;
        self->_game = game;
        [self refresh];
    });
}

- (NSDictionary<NSString *, NSNumber *> *)levels {
    NSMutableDictionary *levels = [_applications mutableCopy];
    if (_game && _gameVolume) levels[_game] = _gameVolume;
    return levels;
}

- (void)refresh {
    if (self.stopped || (_allAudio && self.taps.count)) return;
    NSDictionary *levels = [self levels];
    NSMutableDictionary<NSString *, NSMutableSet *> *running = [NSMutableDictionary dictionary];
    if (!_allAudio) {
        for (NSRunningApplication *app in NSWorkspace.sharedWorkspace.runningApplications) {
            NSString *path = app.executableURL.path;
            if (!path || !levels[path] || app.terminated || app.processIdentifier == getpid()) continue;
            if (!running[path]) running[path] = [NSMutableSet set];
            [running[path] addObject:@(app.processIdentifier)];
        }
        NSMutableDictionary *retained = [self.taps mutableCopy] ?: [NSMutableDictionary dictionary];
        for (NSString *path in self.taps) {
            CLAppStream *tap = self.taps[path];
            if (![tap.pids isEqual:running[path]]) {
                [tap stop];
                [retained removeObjectForKey:path];
            } else {
                tap.gain = [levels[path] floatValue] / 100;
            }
        }
        self.taps = retained;
        if (retained.count == running.count) return;
    }
    // Even when a new snapshot is in flight, remove any old game that
    // is no longer in the selected mix before waiting for that snapshot.
    if (_pendingSince) {
        if (clipp_audio_clock() - _pendingSince >= 5 * Rate) {
            self.streamError = @"ScreenCaptureKit did not return the selected audio sources";
        }
        return;
    }
    _pendingSince = clipp_audio_clock();
    __weak CLCaptureAudio *weakSelf = self;
    [SCShareableContent getShareableContentExcludingDesktopWindows:YES onScreenWindowsOnly:NO
        completionHandler:^(SCShareableContent *content, NSError *reason) {
            CLCaptureAudio *owner = weakSelf;
            if (!owner) return;
            dispatch_async(owner->_discovery, ^{
                owner->_pendingSince = 0;
                if (owner.stopped) return;
                if (!content.displays.count) {
                    owner.streamError = reason.localizedDescription ?: @"Cannot open shared audio";
                    return;
                }
                [owner openStreams:content];
            });
        }];
}

- (void)openStreams:(SCShareableContent *)content {
    SCDisplay *display = content.displays.firstObject;
    if (_allAudio) {
        CLAppStream *tap = [CLAppStream new];
        tap.gain = 1;
        [tap start:[[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]]];
        self.taps = @{ @"system": tap };
        return;
    }
    // Resolve the executable again after the asynchronous snapshot. An empty
    // match remains silent. It must never become an unfiltered system mix.
    NSDictionary *levels = [self levels];
    NSMutableDictionary *taps = [self.taps mutableCopy] ?: [NSMutableDictionary dictionary];
    for (NSString *path in levels) {
        if (taps[path]) continue;
        NSMutableArray *included = [NSMutableArray array];
        NSMutableSet *pids = [NSMutableSet set];
        for (SCRunningApplication *item in content.applications) {
            if (item.processID == getpid()) continue;
            NSRunningApplication *app =
                [NSRunningApplication runningApplicationWithProcessIdentifier:item.processID];
            if (![app.executableURL.path isEqualToString:path] || app.terminated) continue;
            [included addObject:item];
            [pids addObject:@(item.processID)];
        }
        if (!included.count) continue;
        SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display
                                                    includingApplications:included
                                                         exceptingWindows:@[]];
        CLAppStream *tap = [CLAppStream new];
        tap.gain = [levels[path] floatValue] / 100;
        tap.pids = pids;
        [tap start:filter];
        taps[path] = tap;
    }
    self.taps = taps;
}

- (NSString *)failure {
    if (_device && !_device.connected) return @"The selected microphone disconnected";
    for (CLAppStream *tap in self.taps.allValues) {
        if (tap.pcm.failure) return tap.pcm.failure;
    }
    return _mic.failure ?: _system.failure ?: self.streamError;
}

- (void)mix:(float *)stereo count:(size_t)count at:(int64_t)start mic:(BOOL)mic {
    if (mic) {
        [_mic mix:stereo count:count at:start gain:1];
    } else {
        [_system mix:stereo count:count at:start gain:1];
        for (CLAppStream *tap in self.taps.allValues) {
            [tap.pcm mix:stereo count:count at:start gain:tap.gain];
        }
    }
}
@end

void clipp_audio_game(void *context, const char *path) {
    @autoreleasepool {
        CLScreen *screen = (__bridge CLScreen *)context;
        [screen.audio setGamePath:path ? [NSString stringWithUTF8String:path] : nil];
    }
}

void clipp_audio_mix(void *context, bool mic, int64_t start, float *stereo, size_t count) {
    @autoreleasepool {
        CLScreen *screen = (__bridge CLScreen *)context;
        [screen.audio mix:stereo count:count at:start mic:mic];
    }
}

char *clipp_audio_choices(void) {
    @autoreleasepool {
        NSMutableArray *devices = [NSMutableArray array], *apps = [NSMutableArray array];
        AVCaptureDeviceDiscoverySession *discovery = [AVCaptureDeviceDiscoverySession
            discoverySessionWithDeviceTypes:@[ AVCaptureDeviceTypeMicrophone, AVCaptureDeviceTypeExternal ]
            mediaType:AVMediaTypeAudio position:AVCaptureDevicePositionUnspecified];
        for (AVCaptureDevice *device in discovery.devices) {
            if (!device.connected || !device.uniqueID.length || !device.localizedName.length) continue;
            [devices addObject:@{ @"id": device.uniqueID, @"label": device.localizedName }];
            if (devices.count == 64) break;
        }
        for (NSRunningApplication *app in NSWorkspace.sharedWorkspace.runningApplications) {
            NSString *path = app.executableURL.path;
            if (app.activationPolicy != NSApplicationActivationPolicyRegular ||
                app.processIdentifier == getpid() || !path.length || !app.localizedName.length) continue;
            [apps addObject:@{ @"id": path, @"label": app.localizedName }];
            if (apps.count == 64) break;
        }
        NSData *bytes = [NSJSONSerialization dataWithJSONObject:@[devices, apps] options:0 error:NULL];
        return bytes ? strndup(bytes.bytes, bytes.length) : NULL;
    }
}

bool clipp_talk_fixture(void) {
    CMTime pressed = kCMTimeInvalid;
    CMTime now = CMTimeMake(1, 1);
    // All three queued packets arrive together. Even the one that straddles
    // the press by a single sample must be silent.
    for (int i = 2; i >= 0; --i) {
        if (allowTalkPacket(&pressed, YES, now, CMTimeMake(Rate - 1 - i * 480, Rate))) return false;
    }
    CMTime next = CMTimeMake(1020, 1000);
    if (allowTalkPacket(&pressed, YES, next, kCMTimeInvalid) ||
        allowTalkPacket(&pressed, YES, next, kCMTimeIndefinite) ||
        allowTalkPacket(&pressed, YES, next, CMTimeMake(2, 1)) ||
        allowTalkPacket(&pressed, YES, next, CMTimeMakeWithEpoch(Rate, Rate, 1))) return false;
    if (!allowTalkPacket(&pressed, YES, next, CMTimeMake(Rate, Rate))) return false;
    if (allowTalkPacket(&pressed, NO, next, now)) return false;
    CMTime later = CMTimeMake(1050, 1000);
    return !allowTalkPacket(&pressed, YES, later, next) &&
           !allowTalkPacket(&pressed, YES, later, next) &&
           allowTalkPacket(&pressed, YES, CMTimeMake(1060, 1000), later);
}

// Use a real CoreMedia packet and converter, without touching any device.
bool clipp_pcm_fixture(float *output, bool allowed, bool late, bool resample) {
    @autoreleasepool {
        enum { Frames = 480 };
        float samples[Frames * 2];
        for (size_t i = 0; i < Frames; ++i) {
            samples[2 * i] = 0.5;
            samples[2 * i + 1] = -0.25;
        }
        AudioStreamBasicDescription asbd = {
            .mSampleRate = resample ? 44100 : Rate, .mFormatID = kAudioFormatLinearPCM,
            .mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            .mBytesPerPacket = 8, .mFramesPerPacket = 1, .mBytesPerFrame = 8,
            .mChannelsPerFrame = 2, .mBitsPerChannel = 32
        };
        CMAudioFormatDescriptionRef format;
        if (CMAudioFormatDescriptionCreate(NULL, &asbd, 0, NULL, 0, NULL, NULL, &format)) return false;
        CMBlockBufferRef block;
        if (CMBlockBufferCreateWithMemoryBlock(NULL, samples, sizeof samples, kCFAllocatorNull,
                NULL, 0, sizeof samples, 0, &block)) {
            CFRelease(format);
            return false;
        }
        int64_t start = clipp_audio_clock();
        CMSampleBufferRef sample;
        OSStatus status = CMAudioSampleBufferCreateReadyWithPacketDescriptions(
            NULL, block, format, Frames, CMTimeMake(start, Rate), NULL, &sample);
        CFRelease(block);
        CFRelease(format);
        if (status) return false;
        CLPCM *pcm = [CLPCM new];
        [pcm receive:sample allowed:allowed];
        CFRelease(sample);
        [pcm mix:output count:Frames at:start + (late ? Capacity : 0) gain:0.5];
        return pcm.failure == nil;
    }
}
