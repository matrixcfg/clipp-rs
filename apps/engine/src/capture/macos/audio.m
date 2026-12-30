#import "capture.h"
#import <AppKit/AppKit.h>
#include <math.h>

extern uint32_t clipp_record_talk_events(uint16_t key);

enum { Rate = 48000, Capacity = Rate / 2 };

int64_t clipp_audio_clock(void) {
    CMTime now = CMClockGetTime(CMClockGetHostTimeClock());
    return CMTimeConvertScale(now, Rate, kCMTimeRoundingMethod_Default).value;
}

// Packets can arrive in bursts and individual applications may be silent.
// Time-stamp the slots so an empty interval never replays old audio.
@interface CLPCM : NSObject
@property(atomic, copy) NSString *failure;
- (void)receive:(CMSampleBufferRef)sample allowed:(BOOL)allowed at:(int64_t)now
       appClock:(CMClockOrTimebaseRef)clock;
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

- (void)receive:(CMSampleBufferRef)sample allowed:(BOOL)allowed at:(int64_t)now
       appClock:(CMClockOrTimebaseRef)clock {
    if (!allowed) {
        // Gate before conversion and clear the resampler's delayed samples.
        [_converter reset];
        _next = 0;
        return;
    }
    if (!CMSampleBufferDataIsReady(sample) || !CMSampleBufferGetNumSamples(sample)) return;
    CMTime pts = CMSampleBufferGetPresentationTimeStamp(sample);
    if (clock && clock != CMClockGetHostTimeClock() && CMTIME_IS_NUMERIC(pts)) {
        pts = CMSyncConvertTime(pts, clock, CMClockGetHostTimeClock());
    }
    // Never move a late application packet across a game or mute change.
    CMTimeRoundingMethod rounding = clock ? kCMTimeRoundingMethod_RoundTowardNegativeInfinity
                                          : kCMTimeRoundingMethod_Default;
    int64_t start = CMTimeConvertScale(pts, Rate, rounding).value;
    if (clock && (!CMTIME_IS_NUMERIC(pts) || pts.epoch || start < now - Capacity || start > now)) return;
    if (![self convert:sample]) {
        self.failure = @"Could not convert captured audio to stereo";
        return;
    }
    if (!clock) {
        // Some microphones report a different clock domain.
        if (!CMTIME_IS_NUMERIC(pts) || start < now - Rate / 25 || start > now + Rate / 25) {
            start = now - _output.frameLength;
        }
        if (_next && llabs(start - _next) <= Rate / 200) start = _next;
        _next = start + _output.frameLength;
    }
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
@property(atomic) BOOL started;
- (void)start:(SCContentFilter *)filter pending:(dispatch_group_t)pending;
- (void)stop;
@end

@implementation CLAppStream
- (void)start:(SCContentFilter *)filter pending:(dispatch_group_t)pending {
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
    if (pending) dispatch_group_enter(pending);
    [_stream startCaptureWithCompletionHandler:^(NSError *reason) {
        CLAppStream *tap = weakSelf;
        if (reason) tap.pcm.failure = reason.localizedDescription;
        else tap.started = YES;
        if (pending) dispatch_group_leave(pending);
    }];
    if (pending) return;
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
    if (type != SCStreamOutputTypeAudio) return;
    CMClockOrTimebaseRef clock = _pids ? stream.synchronizationClock : NULL;
    if (_pids && !clock) return;
    [_pcm receive:sample allowed:YES at:clipp_audio_clock() appClock:clock];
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

typedef struct {
    uint16_t key;
    uint32_t events;
    CMTime since;
} TalkHold;

static BOOL allowTalkPacket(TalkHold *hold, uint32_t events, CMTime now,
                            CMClockOrTimebaseRef streamClock, CMTime start) {
    if (!events || !streamClock || !CMTIME_IS_NUMERIC(now)) {
        hold->since = kCMTimeInvalid;
        return NO;
    }
    // Quartz counts both edges of a modifier, so a single change between
    // stable down states must belong to another key. For the middle button
    // we count presses only. Restart on any possible re-press or counter reset.
    BOOL changed = events != hold->events && (hold->key == 4 || events != hold->events + 1);
    hold->events = events;
    if (changed || !CMTIME_IS_NUMERIC(hold->since) || hold->since.epoch != now.epoch ||
        CMTimeCompare(hold->since, now) > 0) {
        hold->since = now;
        return NO;
    }
    // ScreenCaptureKit timestamps its buffers on the stream clock. Map the
    // original PTS to the hold's host clock before the mixer can rebase it.
    CMClockRef host = CMClockGetHostTimeClock();
    if (streamClock != host && CMTIME_IS_NUMERIC(start)) {
        start = CMSyncConvertTime(start, streamClock, host);
    }
    return CMTIME_IS_NUMERIC(start) && start.epoch == now.epoch &&
           CMTimeCompare(start, hold->since) >= 0 && CMTimeCompare(start, now) <= 0;
}

static BOOL audioOwner(NSString *path, pid_t pid, NSString *game, pid_t gameOwner) {
    if (pid <= 0 || pid == getpid()) return NO;
    return !gameOwner || ![game isEqualToString:path] || gameOwner == pid;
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
    NSDictionary<NSString *, NSNumber *> *_slots;
    NSNumber *_gameVolume;
    NSString *_game;
    NSString *_previousGame;
    NSDictionary<NSString *, CLAppStream *> *_previousTaps;
    int64_t _gameSince, _previousSince, _previousUntil;
    pid_t _gameOwner;
    dispatch_queue_t _discovery;
    dispatch_source_t _timer;
    BOOL _allAudio;
    TalkHold _talk;
    int64_t _pendingSince;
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
        _talk.key = [settings[@"talk"] unsignedShortValue];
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
        NSMutableDictionary *slots = [NSMutableDictionary dictionary];
        if ([settings[@"applications"] isKindOfClass:NSArray.class]) {
            NSUInteger next = [settings[@"gameVolume"] isKindOfClass:NSNumber.class] ? 1 : 0;
            for (NSDictionary *app in settings[@"applications"]) {
                slots[app[@"executable"]] = @(next++);
                apps[app[@"executable"]] = app[@"volume"];
            }
        }
        _applications = apps;
        _slots = slots;
        if ([settings[@"gameVolume"] isKindOfClass:NSNumber.class]) {
            _gameVolume = settings[@"gameVolume"];
            if ([settings[@"game"] isKindOfClass:NSString.class]) _game = settings[@"game"];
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
    return YES;
}

- (BOOL)waitForTaps:(dispatch_group_t)pending until:(dispatch_time_t)deadline error:(char *)error {
    if (dispatch_group_wait(pending, deadline)) {
        clipp_failure(error, @"The selected audio streams did not start in time");
        return NO;
    }
    NSString *failure = self.failure;
    if (failure) {
        clipp_failure(error, failure);
        return NO;
    }
    return YES;
}

- (BOOL)startTaps:(SCShareableContent *)content owner:(pid_t)owner error:(char *)error {
    if (!_allAudio && !_applications.count && !_gameVolume) return YES;
    if (!content.displays.count || (_game && owner <= 0)) {
        clipp_failure(error, @"Cannot open the selected audio sources");
        return NO;
    }
    // Reuse the same source list as the picture. Do not start the recording
    // clock until all present taps have started. An absent app has no tap.
    _discovery = dispatch_queue_create("clipp.applications", DISPATCH_QUEUE_SERIAL);
    if (_game) _gameOwner = owner;
    dispatch_group_t pending = dispatch_group_create();
    [self openStreams:content pending:pending];
    if (_game && !self.taps[_game]) {
        clipp_failure(error, @"The selected game is no longer available for audio");
        return NO;
    }
    dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC);
    if (![self waitForTaps:pending until:deadline error:error]) return NO;
    // The full mix and a fixed game window never need periodic rediscovery.
    if (_applications.count || (_gameVolume && !_gameOwner)) {
        _timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, _discovery);
        dispatch_source_set_timer(_timer, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC),
                                  2 * NSEC_PER_SEC, 100 * NSEC_PER_MSEC);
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
        if (_talk.key) {
            uint32_t events = clipp_record_talk_events(_talk.key);
            CMTime now = CMClockGetTime(CMClockGetHostTimeClock());
            allowed = allowTalkPacket(&_talk, events, now, stream.synchronizationClock,
                                      CMSampleBufferGetPresentationTimeStamp(sample));
        }
        [_mic receive:sample allowed:allowed at:clipp_audio_clock() appClock:NULL];
    }
    if (type == SCStreamOutputTypeAudio) {
        [_system receive:sample allowed:YES at:clipp_audio_clock() appClock:NULL];
    }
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

- (void)changeGame:(NSString *)game at:(CMTime)time {
    // The PCM reader trails capture by 50 ms. Keep buffered samples on
    // their original tracks, including any muted application levels.
    @synchronized (self) {
        _previousGame = _game;
        _previousSince = _gameSince;
        _previousTaps = self.taps;
        _game = game;
        // Leave the one frame straddling a fractional switch silent.
        _previousUntil = CMTimeConvertScale(time, Rate, kCMTimeRoundingMethod_RoundTowardNegativeInfinity).value;
        _gameSince = CMTimeConvertScale(time, Rate, kCMTimeRoundingMethod_RoundTowardPositiveInfinity).value;
    }
}

- (void)setGamePath:(NSString *)game {
    if (!_gameVolume || _gameOwner) return;
    dispatch_async(_discovery, ^{
        if (self->_game == game || [self->_game isEqualToString:game]) return;
        [self changeGame:game at:CMClockGetTime(CMClockGetHostTimeClock())];
        [self refresh];
    });
}

- (NSDictionary<NSString *, NSNumber *> *)levels {
    NSMutableDictionary *levels = [_applications mutableCopy];
    if (_game && _gameVolume) levels[_game] = _gameVolume;
    return levels;
}

- (void)refresh {
    if (self.stopped || _allAudio) return;
    NSDictionary *levels = [self levels];
    NSMutableDictionary<NSString *, NSMutableSet *> *running = [NSMutableDictionary dictionary];
    // The automatic game tap has the lifetime of the selected window.
    // A transient workspace snapshot must never exchange it for a sibling.
    if (_gameOwner) running[_game] = [NSMutableSet setWithObject:@(_gameOwner)];
    for (NSRunningApplication *app in NSWorkspace.sharedWorkspace.runningApplications) {
        NSString *path = app.executableURL.path;
        if (!path || !levels[path] || app.terminated ||
            !audioOwner(path, app.processIdentifier, _game, _gameOwner)) continue;
        if (!running[path]) running[path] = [NSMutableSet set];
        [running[path] addObject:@(app.processIdentifier)];
    }
    NSMutableDictionary *retained = [self.taps mutableCopy] ?: [NSMutableDictionary dictionary];
    for (NSString *path in self.taps) {
        CLAppStream *tap = self.taps[path];
        if (![tap.pids isEqual:running[path]]) {
            [tap stop];
            [retained removeObjectForKey:path];
        }
    }
    self.taps = retained;
    if (retained.count == running.count) return;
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
                [owner openStreams:content pending:nil];
            });
        }];
}

- (void)openStreams:(SCShareableContent *)content pending:(dispatch_group_t)pending {
    SCDisplay *display = content.displays.firstObject;
    if (_allAudio) {
        CLAppStream *tap = [CLAppStream new];
        [tap start:[[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]]
           pending:pending];
        self.taps = @{ @"system": tap };
        return;
    }
    // Resolve the executable again after the asynchronous snapshot. An empty
    // match remains silent. It must never become an unfiltered system mix.
    NSDictionary *levels = [self levels];
    if (!levels.count) return;
    NSMutableDictionary *taps = [self.taps mutableCopy] ?: [NSMutableDictionary dictionary];
    NSMutableDictionary<NSString *, NSMutableArray *> *matches = [NSMutableDictionary dictionary];
    for (SCRunningApplication *item in content.applications) {
        NSRunningApplication *app =
            [NSRunningApplication runningApplicationWithProcessIdentifier:item.processID];
        NSString *path = app.executableURL.path;
        if (!path || !levels[path] || taps[path] || app.terminated ||
            !audioOwner(path, item.processID, _game, _gameOwner)) continue;
        if (!matches[path]) matches[path] = [NSMutableArray array];
        [matches[path] addObject:item];
    }
    for (NSString *path in matches) {
        NSArray *included = matches[path];
        if (!included.count) continue;
        NSMutableSet *pids = [NSMutableSet set];
        for (SCRunningApplication *item in included) [pids addObject:@(item.processID)];
        SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display
                                                    includingApplications:included
                                                         exceptingWindows:@[]];
        CLAppStream *tap = [CLAppStream new];
        tap.pids = pids;
        [tap start:filter pending:pending];
        taps[path] = tap;
    }
    self.taps = taps;
}

- (NSString *)failure {
    if (_device && !_device.connected) return @"The selected microphone disconnected";
    for (CLAppStream *tap in self.taps.allValues) {
        if (!tap.pcm.failure) continue;
        // A disappearing application may end its stream before rediscovery.
        // Leave that slot silent until refresh replaces the tap.
        BOOL missing = NO;
        for (NSNumber *pid in tap.pids) {
            NSRunningApplication *app =
                [NSRunningApplication runningApplicationWithProcessIdentifier:pid.intValue];
            if (!app || app.terminated) missing = YES;
        }
        if (!missing) return tap.pcm.failure;
    }
    return _mic.failure ?: _system.failure ?: self.streamError;
}

- (void)mix:(float *)stereo count:(size_t)count at:(int64_t)start mic:(BOOL)mic slots:(size_t)slots {
    if (mic) {
        [_mic mix:stereo count:count at:start gain:1];
        return;
    }
    if (_system || _allAudio) {
        CLPCM *pcm = _system ?: self.taps[@"system"].pcm;
        [pcm mix:stereo count:count at:start gain:1];
        return;
    }
    @synchronized (self) {
        // A game change can split a batch. All taps switch on the same sample.
        size_t offset = start < _previousSince ? MIN(count, (size_t)(_previousSince - start)) : 0;
        while (offset < count) {
            int64_t frame = start + (int64_t)offset;
            BOOL previous = frame < _previousUntil;
            if (!previous && frame < _gameSince) {
                ++offset;
                continue;
            }
            size_t frames = count - offset;
            if (previous) frames = MIN(frames, (size_t)(_previousUntil - frame));
            NSString *game = previous ? _previousGame : _game;
            NSDictionary<NSString *, CLAppStream *> *taps = previous ? _previousTaps : self.taps;
            for (NSString *path in taps) {
                BOOL isGame = [path isEqualToString:game];
                float gain = (isGame ? _gameVolume : _applications[path]).floatValue / 100;
                NSUInteger slot = isGame || slots == 1 ? 0 : _slots[path].unsignedIntegerValue;
                if (gain > 0 && slot < slots) {
                    [taps[path].pcm mix:stereo + 2 * (count * slot + offset)
                                  count:frames at:frame gain:gain];
                }
            }
            offset += frames;
        }
        if (start >= _gameSince) _previousTaps = nil;
    }
}
@end

void clipp_audio_game(void *context, const char *path) {
    @autoreleasepool {
        CLScreen *screen = (__bridge CLScreen *)context;
        [screen.audio setGamePath:path ? [NSString stringWithUTF8String:path] : nil];
    }
}

void clipp_audio_mix(void *context, bool mic, int64_t start, float *stereo, size_t count, size_t slots) {
    @autoreleasepool {
        CLScreen *screen = (__bridge CLScreen *)context;
        [screen.audio mix:stereo count:count at:start mic:mic slots:slots];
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

enum { Frames = 480, PacketStart = Rate };
static CLPCM *pcmPacket(bool allowed, bool resample, unsigned cycles, bool app);

static float fixtureTone(unsigned cycles, size_t frame) {
    return 0.5 * sin(2 * M_PI * cycles * frame / Frames);
}

bool clipp_audio_start_fixture(void) {
    @autoreleasepool {
        pid_t game = getpid() + 1, other = game + 1;
        if (!audioOwner(@"/game", game, @"/game", game) ||
            audioOwner(@"/game", other, @"/game", game) ||
            !audioOwner(@"/chat", other, @"/game", game) ||
            audioOwner(@"/chat", getpid(), @"/game", game)) return false;
        CLCaptureAudio *audio = [CLCaptureAudio new];
        dispatch_group_t pending = dispatch_group_create();
        char error[512] = {0};
        // An absent app has no tap and must never delay the video.
        if (![audio waitForTaps:pending until:DISPATCH_TIME_NOW error:error]) return false;
        // Switch to the muted app inside a queued packet. Only samples
        // from the switch onward may use its game level.
        NSDictionary *settings = @{
            @"game": @"/game", @"gameVolume": @75,
            @"applications": @[@{ @"executable": @"/chat", @"volume": @0 },
                                @{ @"executable": @"/game", @"volume": @25 }]
        };
        if (![audio configure:nil settings:settings filter:nil error:error]) return false;
        CLAppStream *tap = [CLAppStream new], *chat = [CLAppStream new];
        tap.pcm = pcmPacket(true, false, 4, true);
        chat.pcm = pcmPacket(true, false, 9, true);
        audio.taps = @{ @"/game": tap, @"/chat": chat };
        enum { Switch = 213, Samples = Frames * 2 };
        [audio changeGame:@"/chat" at:CMTimeMake(2 * (PacketStart + Switch) - 1, Rate * 2)];
        float slots[3 * Samples] = {0};
        [audio mix:slots count:Frames at:PacketStart mic:NO slots:3];
        for (size_t i = 0; i < Samples; ++i) {
            if (i / 2 == Switch - 1) {
                if (slots[i] || slots[Samples + i] || slots[2 * Samples + i]) return false;
                continue;
            }
            BOOL switched = i / 2 >= Switch;
            if (slots[i] != 0.75f * fixtureTone(switched ? 9 : 4, i / 2) ||
                slots[Samples + i] != 0 ||
                slots[2 * Samples + i] != (switched ? 0.25f * fixtureTone(4, i / 2) : 0)) return false;
        }
        dispatch_group_enter(pending);
        BOOL early = [audio waitForTaps:pending until:DISPATCH_TIME_NOW error:error];
        dispatch_group_leave(pending);
        if (early || !strstr(error, "did not start")) return false;
        if (![audio waitForTaps:pending until:DISPATCH_TIME_NOW error:error]) return false;
        tap.pcm.failure = @"Unable to attach";
        return ![audio waitForTaps:pending until:DISPATCH_TIME_NOW error:error] &&
               strcmp(error, "Unable to attach") == 0;
    }
}

bool clipp_talk_fixture(void) {
    TalkHold hold = {.key = 0xa3};
    const uint32_t pressed = 42;
    CMClockRef host = CMClockGetHostTimeClock();
    CMTime now = CMTimeMake(1, 1);
    // All three queued packets arrive together. Even the one that straddles
    // the press by a single sample must be silent.
    for (int i = 2; i >= 0; --i) {
        CMTime start = CMTimeMake(Rate - 1 - i * 480, Rate);
        if (allowTalkPacket(&hold, pressed, now, host, start)) return false;
    }
    CMTime next = CMTimeMake(1020, 1000);
    if (allowTalkPacket(&hold, pressed, next, host, kCMTimeInvalid) ||
        allowTalkPacket(&hold, pressed, next, host, kCMTimeIndefinite) ||
        allowTalkPacket(&hold, pressed, next, host, CMTimeMake(2, 1)) ||
        allowTalkPacket(&hold, pressed, next, host, CMTimeMakeWithEpoch(Rate, Rate, 1))) return false;
    if (!allowTalkPacket(&hold, pressed, next, host, CMTimeMake(Rate, Rate))) return false;
    if (allowTalkPacket(&hold, 0, next, host, now)) return false;
    CMTime later = CMTimeMake(1050, 1000);
    return !allowTalkPacket(&hold, pressed, later, host, next) &&
           !allowTalkPacket(&hold, pressed, later, host, next) &&
           allowTalkPacket(&hold, pressed, CMTimeMake(1060, 1000), host, later);
}

bool clipp_talk_gap_fixture(uint16_t key) {
    TalkHold hold = {.key = key};
    CMClockRef host = CMClockGetHostTimeClock();
    CMTime first = CMTimeMake(1000, 1000), delivery = CMTimeMake(1030, 1000);
    CMTime packet = CMTimeMake(1010, 1000);
    if (allowTalkPacket(&hold, 42, first, host, first)) return false;

    // The 1010–1020 ms packet would pass on a continuous hold, even if a
    // different modifier changed once. No callback observes the release at
    // 1005 ms or the re-press at 1025 ms, only the counter at delivery.
    TalkHold continuous = hold;
    if (!allowTalkPacket(&continuous, key == 4 ? 42 : 43, delivery, host, packet)) return false;
    uint32_t events = key == 4 ? 43 : 44;
    if (allowTalkPacket(&hold, events, delivery, host, packet) ||
        allowTalkPacket(&hold, events, delivery, host, packet)) return false;
    CMTime next = CMTimeMake(1040, 1000);
    if (!allowTalkPacket(&hold, events, next, host, delivery)) return false;
    // A counter reset or unavailable snapshot cannot extend the prior hold.
    return !allowTalkPacket(&hold, 1, next, host, delivery) &&
           !allowTalkPacket(&hold, 0, next, host, next) &&
           !allowTalkPacket(&hold, 1, next, host, next);
}

bool clipp_talk_clock_fixture(void) {
    // Stream PTS runs 20 ms ahead of host time. The second queued packet
    // looks as recent as the observed re-press at 1030 ms, but began at 1010.
    CMTimebaseRef stream;
    if (CMTimebaseCreateWithSourceClock(NULL, CMClockGetHostTimeClock(), &stream)) return false;
    TalkHold hold = {.key = 0xa3};
    CMTime first = CMTimeMake(1000, 1000), anchor = CMTimeMake(1020, 1000);
    CMTime repress = CMTimeMake(1030, 1000), queued = CMTimeMake(1040, 1000);
    CMTime next = CMTimeMake(1050, 1000), fresh = CMTimeMake(1051, 1000);
    bool ok = !CMTimebaseSetRateAndAnchorTime(stream, 1, anchor, first) &&
              !allowTalkPacket(&hold, 42, first, stream, anchor) &&
              !allowTalkPacket(&hold, 44, repress, stream, anchor) &&
              !allowTalkPacket(&hold, 44, queued, stream, repress) &&
               allowTalkPacket(&hold, 44, next, stream, fresh) &&
              !allowTalkPacket(&hold, 44, next, NULL, queued) &&
              !allowTalkPacket(&hold, 44, next, stream, fresh);
    CFRelease(stream);
    return ok;
}

// Use a real CoreMedia packet and converter, without touching any device.
static CLPCM *pcmPacket(bool allowed, bool resample, unsigned cycles, bool app) {
    @autoreleasepool {
        float samples[Frames * 2];
        for (size_t i = 0; i < Frames; ++i) {
            if (cycles) {
                samples[2 * i] = samples[2 * i + 1] = fixtureTone(cycles, i);
            } else {
                samples[2 * i] = 0.5;
                samples[2 * i + 1] = -0.25;
            }
        }
        AudioStreamBasicDescription asbd = {
            .mSampleRate = resample ? 44100 : Rate, .mFormatID = kAudioFormatLinearPCM,
            .mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            .mBytesPerPacket = 8, .mFramesPerPacket = 1, .mBytesPerFrame = 8,
            .mChannelsPerFrame = 2, .mBitsPerChannel = 32
        };
        CMAudioFormatDescriptionRef format;
        if (CMAudioFormatDescriptionCreate(NULL, &asbd, 0, NULL, 0, NULL, NULL, &format)) return nil;
        CMBlockBufferRef block;
        if (CMBlockBufferCreateWithMemoryBlock(NULL, samples, sizeof samples, kCFAllocatorNull,
                NULL, 0, sizeof samples, 0, &block)) {
            CFRelease(format);
            return nil;
        }
        CMSampleBufferRef sample;
        // Application packets arrive 60 ms late, just before a sample boundary.
        CMTime pts = app ? CMTimeMake(4 * PacketStart + 3, 4 * Rate) : CMTimeMake(PacketStart, Rate);
        OSStatus status = CMAudioSampleBufferCreateReadyWithPacketDescriptions(
            NULL, block, format, Frames, pts, NULL, &sample);
        CFRelease(block);
        CFRelease(format);
        if (status) return nil;
        CLPCM *pcm = [CLPCM new];
        [pcm receive:sample allowed:allowed at:PacketStart + (app ? Rate * 60 / 1000 : Frames)
            appClock:app ? CMClockGetHostTimeClock() : NULL];
        CFRelease(sample);
        return pcm;
    }
}

bool clipp_pcm_fixture(float *output, bool allowed, bool late, bool resample, unsigned cycles) {
    @autoreleasepool {
        CLPCM *pcm = pcmPacket(allowed, resample, cycles, false);
        [pcm mix:output count:Frames at:PacketStart + (late ? Capacity : 0) gain:0.5];
        return pcm && !pcm.failure;
    }
}
