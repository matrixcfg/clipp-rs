#import "player.h"
#import <AVFoundation/AVFoundation.h>
#import <CoreImage/CoreImage.h>

@interface ClipPlayer : NSObject
@property (strong) AVPlayer *player;
@property (strong) AVPlayerItemVideoOutput *output;
@property (copy) NSArray<AVPlayerItemTrack *> *audio;
@property (atomic) NSUInteger seekID;
@property (atomic) NSUInteger completed;
@property (atomic) BOOL ended;
@property (atomic) BOOL failed;
@end

@implementation ClipPlayer
- (void)finished:(NSNotification *)notice {
    if (self.seekID == self.completed) self.ended = YES;
}

- (void)playbackFailed:(NSNotification *)notice {
    self.failed = YES;
}

- (BOOL)selectTrack:(NSUInteger)index {
    if (index >= self.audio.count) return NO;
    NSUInteger i = 0;
    for (AVPlayerItemTrack *track in self.audio) {
        track.enabled = i++ == index;
    }
    return self.audio[index].enabled;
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
        // Let AVFoundation negotiate the decoder's efficient native pixel
        // format. Core Image converts only the frames that Slint will display.
        clip.output = [[AVPlayerItemVideoOutput alloc] initWithPixelBufferAttributes:nil];
        if (!clip.output) return NULL;
        clip.output.suppressesPlayerRendering = YES;
        [item addOutput:clip.output];
        clip.player = [AVPlayer playerWithPlayerItem:item];
        if (!clip.player) return NULL;
        clip.player.muted = muted;
        clip.player.volume = volume / 100.f;
        clip.player.actionAtItemEnd = AVPlayerActionAtItemEndPause;
        clip.player.appliesMediaSelectionCriteriaAutomatically = NO;
        NSNotificationCenter *center = NSNotificationCenter.defaultCenter;
        [center addObserver:clip selector:@selector(finished:)
                    name:AVPlayerItemDidPlayToEndTimeNotification object:item];
        [center addObserver:clip selector:@selector(playbackFailed:)
                    name:AVPlayerItemFailedToPlayToEndTimeNotification object:item];
        return (__bridge_retained void *)clip;
    }
}

void clipp_player_close(void *handle) {
    @autoreleasepool {
        ClipPlayer *clip = (__bridge_transfer ClipPlayer *)handle;
        [NSNotificationCenter.defaultCenter removeObserver:clip];
        [clip.player pause];
        [clip.player.currentItem cancelPendingSeeks];
        [clip.player.currentItem removeOutput:clip.output];
        [clip.player replaceCurrentItemWithPlayerItem:nil];
    }
}

int clipp_player_time(void *handle, PlayerTime *time) {
    @autoreleasepool {
        ClipPlayer *clip = (__bridge ClipPlayer *)handle;
        AVPlayerItem *item = clip.player.currentItem;
        if (clip.failed || item.status == AVPlayerItemStatusFailed ||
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
            if (!video) return -1;
            clip.audio = audio;
            if (audio.count > 1) [clip selectTrack:0];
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
        return 1;
    }
}

void clipp_player_seek(void *handle, double seconds) {
    ClipPlayer *clip = (__bridge ClipPlayer *)handle;
    NSUInteger seek = clip.seekID + 1;
    clip.seekID = seek;
    clip.ended = NO;
    __weak ClipPlayer *weak = clip;
    [clip.player seekToTime:CMTimeMakeWithSeconds(seconds, 1000000)
            toleranceBefore:kCMTimeZero toleranceAfter:kCMTimeZero
            completionHandler:^(BOOL finished) {
        ClipPlayer *current = weak;
        if (current.seekID == seek) current.completed = seek;
    }];
}

void clipp_player_rate(void *handle, float rate) {
    ((__bridge ClipPlayer *)handle).player.rate = rate;
}

void clipp_player_muted(void *handle, bool muted) {
    ((__bridge ClipPlayer *)handle).player.muted = muted;
}

void clipp_player_volume(void *handle, uint8_t volume) {
    ((__bridge ClipPlayer *)handle).player.volume = volume / 100.f;
}

bool clipp_player_audio(void *handle, uint32_t index) {
    return [(__bridge ClipPlayer *)handle selectTrack:index];
}
