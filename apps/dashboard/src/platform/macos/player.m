#import "player.h"
#import <AVFoundation/AVFoundation.h>
#import <CoreImage/CoreImage.h>
#include <string.h>

@interface ClipPlayer : NSObject
@property (strong) NSURL *file;
@property (strong) AVPlayer *player;
@property (strong) AVURLAsset *audioAsset;
@property (strong) AVPlayerItemVideoOutput *output;
@property (copy) NSArray<AVPlayerItemTrack *> *audio;
@property (nonatomic) NSUInteger selectedAudio;
@property (nonatomic) BOOL muted;
@property (nonatomic) BOOL presented;
@property (atomic) NSUInteger seekID;
@property (atomic) NSUInteger completed;
@property (atomic) BOOL ended;
@property (atomic, copy) NSString *failure;
@property (nonatomic, assign) CMTimebaseRef clock;
@property (nonatomic) double duration;
@end

@implementation ClipPlayer
- (void)dealloc {
    if (_clock) CFRelease(_clock);
}

- (void)observe:(AVPlayerItem *)item {
    NSNotificationCenter *center = NSNotificationCenter.defaultCenter;
    [center addObserver:self selector:@selector(finished:)
                name:AVPlayerItemDidPlayToEndTimeNotification object:item];
    [center addObserver:self selector:@selector(playbackFailed:)
                name:AVPlayerItemFailedToPlayToEndTimeNotification object:item];
}

- (void)disconnect {
    [NSNotificationCenter.defaultCenter removeObserver:self];
    [self.audioAsset cancelLoading];
    self.audioAsset = nil;
    [self.player pause];
    [self.player.currentItem cancelPendingSeeks];
    if (self.output) [self.player.currentItem removeOutput:self.output];
    [self.player replaceCurrentItemWithPlayerItem:nil];
    self.output = nil;
    self.audio = nil;
}

- (void)finished:(NSNotification *)notice {
    if (notice.object == self.player.currentItem && self.seekID == self.completed) self.ended = YES;
}

- (void)playbackFailed:(NSNotification *)notice {
    if (notice.object != self.player.currentItem) return;
    NSError *error = notice.userInfo[AVPlayerItemFailedToPlayToEndTimeErrorKey];
    self.failure = error.localizedDescription ?: @"Playback was interrupted";
}

- (BOOL)selectTrack:(NSUInteger)index {
    if (index >= self.audio.count) return NO;
    NSUInteger i = 0;
    for (AVPlayerItemTrack *track in self.audio) {
        track.enabled = i++ == index;
    }
    if (!self.audio[index].enabled) return NO;
    self.selectedAudio = index;
    return YES;
}
@end

void *clipp_context_create(void) {
    @autoreleasepool {
        CIContext *context = [CIContext contextWithOptions:@{kCIContextCacheIntermediates: @NO}];
        return (__bridge_retained void *)context;
    }
}

void clipp_context_release(void *context) {
    CFRelease(context);
}

void *clipp_player_open(const char *file, bool muted, uint8_t volume) {
    @autoreleasepool {
        NSURL *url = [NSURL fileURLWithFileSystemRepresentation:file isDirectory:NO relativeToURL:nil];
        AVPlayerItem *item = [AVPlayerItem playerItemWithURL:url];
        ClipPlayer *clip = [ClipPlayer new];
        clip.file = url;
        // Let AVFoundation negotiate the decoder's efficient native pixel
        // format. Core Image converts only the frames that Slint will display.
        clip.output = [[AVPlayerItemVideoOutput alloc] initWithPixelBufferAttributes:nil];
        if (!clip.output) return NULL;
        clip.output.suppressesPlayerRendering = YES;
        [item addOutput:clip.output];
        clip.player = [AVPlayer playerWithPlayerItem:item];
        if (!clip.player) return NULL;
        // AVPlayer can advance audio even when it cannot decode the video.
        // Don't play those first seconds twice during a software handoff.
        clip.muted = muted;
        clip.player.muted = YES;
        clip.player.volume = volume / 100.f;
        clip.player.actionAtItemEnd = AVPlayerActionAtItemEndPause;
        clip.player.appliesMediaSelectionCriteriaAutomatically = NO;
        [clip observe:item];
        return (__bridge_retained void *)clip;
    }
}

void clipp_player_close(void *handle) {
    @autoreleasepool {
        ClipPlayer *clip = (__bridge_transfer ClipPlayer *)handle;
        [clip disconnect];
    }
}

// An Intel Mac, for example, can decode the AAC in an AV1 clip even if
// AVPlayer rejects the combined file. Keep its audio tracks and clock, with
// FFmpeg supplying just the unsupported video. Never transcode a whole session.
void clipp_player_use_audio(void *handle, double duration, uint32_t tracks) {
    ClipPlayer *clip = (__bridge ClipPlayer *)handle;
    float volume = clip.player.volume;
    [clip disconnect];
    clip.player = [AVPlayer new];
    // Rust holds this clock paused until the first software frame is ready.
    clip.presented = YES;
    clip.player.muted = clip.muted;
    clip.player.volume = volume;
    clip.player.appliesMediaSelectionCriteriaAutomatically = NO;
    clip.failure = nil;
    clip.ended = NO;
    clip.completed = ++clip.seekID;
    clip.duration = duration;
    if (!tracks) {
        CMTimebaseRef clock = NULL;
        if (CMTimebaseCreateWithSourceClock(kCFAllocatorDefault, CMClockGetHostTimeClock(),
                                            &clock) != noErr) {
            clip.failure = @"Could not start the video playback clock";
            return;
        }
        clip.clock = clock;
        CMTimebaseSetTime(clock, kCMTimeZero);
        return;
    }
    // A failed player item may already have cancelled its asset's loading.
    // Give the independent audio reader its own lifetime until the mix is ready.
    clip.audioAsset = [AVURLAsset URLAssetWithURL:clip.file options:nil];
    __weak ClipPlayer *weak = clip;
    [clip.audioAsset loadTracksWithMediaType:AVMediaTypeAudio
        completionHandler:^(NSArray<AVAssetTrack *> *audio, NSError *error) {
        AVMutableComposition *mix = [AVMutableComposition composition];
        NSString *failure = error.localizedDescription;
        if (!failure && audio.count != tracks) {
            failure = @"AVFoundation could not read all the audio tracks";
        }
        CMTime end = kCMTimeZero;
        for (AVAssetTrack *source in audio) {
            if (failure) break;
            AVMutableCompositionTrack *out = [mix addMutableTrackWithMediaType:AVMediaTypeAudio
                                                  preferredTrackID:kCMPersistentTrackID_Invalid];
            CMTimeRange range = source.timeRange;
            NSError *reason = nil;
            if (![out insertTimeRange:range ofTrack:source atTime:range.start error:&reason]) {
                failure = reason.localizedDescription ?: @"AVFoundation could not open the audio track";
                break;
            }
            end = CMTimeMaximum(end, CMTimeRangeGetEnd(range));
        }
        // The microphone or application can stop before the video ends.
        // Preserve the tail of the movie on the audio-only clock.
        CMTime movie = CMTimeMakeWithSeconds(duration, 1000000);
        if (!failure && CMTimeCompare(end, movie) < 0) {
            [mix insertEmptyTimeRange:CMTimeRangeMake(end, CMTimeSubtract(movie, end))];
        }
        dispatch_async(dispatch_get_main_queue(), ^{
            ClipPlayer *clip = weak;
            if (!clip) return;
            clip.audioAsset = nil;
            if (failure) {
                clip.failure = failure;
                return;
            }
            AVPlayerItem *item = [AVPlayerItem playerItemWithAsset:mix];
            [clip observe:item];
            [clip.player replaceCurrentItemWithPlayerItem:item];
        });
    }];
}

size_t clipp_player_error(void *handle, char *message, size_t capacity) {
    @autoreleasepool {
        ClipPlayer *clip = (__bridge ClipPlayer *)handle;
        NSString *reason = clip.failure ?: clip.player.currentItem.error.localizedDescription
                                        ?: clip.player.error.localizedDescription;
        if (![reason getCString:message maxLength:capacity encoding:NSUTF8StringEncoding]) return 0;
        return strlen(message);
    }
}

int clipp_player_time(void *handle, PlayerTime *time) {
    @autoreleasepool {
        ClipPlayer *clip = (__bridge ClipPlayer *)handle;
        if (clip.failure) return -1;
        if (clip.clock) {
            double position = CMTimeGetSeconds(CMTimebaseGetTime(clip.clock));
            *time = (PlayerTime){fmin(position, clip.duration), clip.duration, 0,
                                false, position >= clip.duration};
            return 1;
        }
        AVPlayerItem *item = clip.player.currentItem;
        if (!item) return 0;
        if (item.status == AVPlayerItemStatusFailed ||
            clip.player.status == AVPlayerStatusFailed) return -1;
        if (item.status != AVPlayerItemStatusReadyToPlay) return 0;
        if (!clip.audio) {
            NSMutableArray *audio = [NSMutableArray array];
            BOOL video = NO;
            for (AVPlayerItemTrack *track in item.tracks) {
                AVMediaType type = track.assetTrack.mediaType;
                if ([type isEqualToString:AVMediaTypeAudio]) [audio addObject:track];
                if ([type isEqualToString:AVMediaTypeVideo] && track.enabled) video = YES;
            }
            if (!video && clip.output) return -1;
            clip.audio = audio;
            if (audio.count > 1 && ![clip selectTrack:clip.selectedAudio]) return -1;
        }
        double duration = CMTimeGetSeconds(item.duration);
        if (!(isfinite(duration) && duration > 0)) return 0;
        double position = CMTimeGetSeconds(clip.player.currentTime);
        *time = (PlayerTime){
            isfinite(position) ? fmax(0, position) : 0, duration,
            (uint32_t)clip.audio.count, clip.seekID != clip.completed, clip.ended
        };
        return 1;
    }
}

int clipp_player_frame(void *handle, void *context, uint32_t width, uint32_t height,
                       AllocateFrame allocate, void *destination) {
    @autoreleasepool {
        ClipPlayer *clip = (__bridge ClipPlayer *)handle;
        CMTime time = clip.player.currentTime;
        if (![clip.output hasNewPixelBufferForItemTime:time]) return 0;
        CVPixelBufferRef buffer = [clip.output copyPixelBufferForItemTime:time itemTimeForDisplay:NULL];
        if (!buffer) return 0;
        CIImage *image = [CIImage imageWithCVPixelBuffer:buffer options:@{kCIImageToneMapHDRtoSDR: @YES}];
        CVPixelBufferRelease(buffer);
        CGSize size = image.extent.size;
        if (!image || size.width < 1 || size.height < 1) return -1;
        CGFloat scale = fmin(1, fmin(width / size.width, height / size.height));
        uint32_t w = (uint32_t)fmax(1, floor(size.width * scale));
        uint32_t h = (uint32_t)fmax(1, floor(size.height * scale));
        uint8_t *rgba = allocate(destination, w, h);
        if (!rgba) return -1;
        if (scale < 1) image = [image imageByApplyingTransform:CGAffineTransformMakeScale(scale, scale)];
        CIContext *renderer = (__bridge CIContext *)context;
        [renderer render:image toBitmap:rgba rowBytes:4 * w bounds:CGRectMake(0, 0, w, h)
                  format:kCIFormatRGBA8 colorSpace:NULL];
        if (!clip.presented) {
            clip.presented = YES;
            clip.player.muted = clip.muted;
        }
        return 1;
    }
}

void clipp_player_seek(void *handle, double seconds) {
    ClipPlayer *clip = (__bridge ClipPlayer *)handle;
    if (clip.clock) {
        CMTimebaseSetTime(clip.clock, CMTimeMakeWithSeconds(seconds, 1000000));
        return;
    }
    NSUInteger seek = clip.seekID + 1;
    clip.seekID = seek;
    clip.ended = NO;
    __weak ClipPlayer *weak = clip;
    [clip.player seekToTime:CMTimeMakeWithSeconds(seconds, 1000000)
            toleranceBefore:kCMTimeZero toleranceAfter:kCMTimeZero
            completionHandler:^(BOOL finished) {
        (void)finished;
        ClipPlayer *current = weak;
        if (current.seekID == seek) current.completed = seek;
    }];
}

void clipp_player_rate(void *handle, float rate) {
    ClipPlayer *clip = (__bridge ClipPlayer *)handle;
    if (clip.clock) CMTimebaseSetRate(clip.clock, rate);
    else clip.player.rate = rate;
}

void clipp_player_muted(void *handle, bool muted) {
    ClipPlayer *clip = (__bridge ClipPlayer *)handle;
    clip.muted = muted;
    clip.player.muted = muted || !clip.presented;
}

void clipp_player_volume(void *handle, uint8_t volume) {
    ((__bridge ClipPlayer *)handle).player.volume = volume / 100.f;
}

bool clipp_player_audio(void *handle, uint32_t index) {
    return [(__bridge ClipPlayer *)handle selectTrack:index];
}
