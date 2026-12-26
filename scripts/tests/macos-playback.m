#import "player.h"
#import <Foundation/Foundation.h>
#include <assert.h>
#include <math.h>

// AVFoundation dispatches item changes and seek completions on the main queue.
// The Rust test harness occupies that thread, so exercise the bridge directly.
typedef struct {
    uint32_t width, height;
    uint8_t bytes[960 * 540 * 4];
} Frame;

static uint8_t *reserve(void *context, uint32_t width, uint32_t height) {
    Frame *frame = context;
    assert(width <= 960 && height <= 540);
    frame->width = width;
    frame->height = height;
    return frame->bytes;
}

static int readTime(void *player, PlayerTime *time) {
    int status = clipp_player_time(player, time);
    if (status < 0) {
        char reason[1024] = {0};
        clipp_player_error(player, reason, sizeof(reason));
        fprintf(stderr, "AVFoundation failed: %s\n", reason);
        exit(1);
    }
    return status;
}

static PlayerTime readFrame(void *player, void *renderer, uint32_t width, int channel) {
    static Frame frame;
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:10];
    while (deadline.timeIntervalSinceNow > 0) {
        @autoreleasepool {
            [NSRunLoop.mainRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.01]];
            PlayerTime time = {0};
            int status = readTime(player, &time);
            if (!status || time.seeking) continue;
            int result = clipp_player_frame(player, renderer, width, 540, reserve, &frame);
            assert(result >= 0);
            if (!result) continue;
            assert(frame.width == width && frame.height == width * 9 / 16);
            const uint8_t *upper = frame.bytes + frame.width * frame.height;
            const uint8_t *lower = frame.bytes + frame.width * frame.height * 3;
            fprintf(stderr, "%ux%u at %.3fs, upper RGB %u,%u,%u, lower RGB %u,%u,%u, %u tracks\n",
                frame.width, frame.height, time.seconds, upper[0], upper[1], upper[2],
                lower[0], lower[1], lower[2], time.audio);
            assert(upper[channel] > 170 && lower[2] > 170);
            return time;
        }
    }
    fprintf(stderr, "Timed out waiting for AVFoundation frame\n");
    exit(1);
}

static PlayerTime waitForPosition(void *player, double minimum) {
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:10];
    PlayerTime time = {0};
    int status = 0;
    while (deadline.timeIntervalSinceNow > 0) {
        [NSRunLoop.mainRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.01]];
        status = readTime(player, &time);
        if (status && !time.seeking && time.seconds >= minimum) return time;
    }
    fprintf(stderr, "Timed out waiting for %.3fs, status %d, seeking %d, position %.3fs\n",
            minimum, status, time.seeking, time.seconds);
    exit(1);
}

static void checkAudioClock(const char *file, uint32_t tracks) {
    fprintf(stderr, "Checking fallback with %u audio tracks\n", tracks);
    void *player = clipp_player_open(file, true, 0);
    assert(player);
    clipp_player_use_audio(player, 4.0, tracks);
    PlayerTime time = waitForPosition(player, 0);
    fprintf(stderr, "Loaded %u audio tracks, duration %.3fs\n", time.audio, time.duration);
    assert(time.audio == tracks);
    assert(fabs(time.duration - 4.0) < 0.05);
    if (tracks) assert(clipp_player_audio(player, tracks - 1));

    clipp_player_seek(player, 2.8);
    time = waitForPosition(player, 2.75);
    assert(time.seconds < 2.85 && !time.ended);
    clipp_player_rate(player, 1);
    time = waitForPosition(player, 3.15);
    assert(!time.ended && time.audio == tracks);

    clipp_player_rate(player, 0);
    clipp_player_seek(player, 3.5);
    time = waitForPosition(player, 3.49);
    assert(!time.ended && fabs(time.seconds - 3.5) < 0.01);
    [NSRunLoop.mainRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.05]];
    assert(fabs(waitForPosition(player, 3.49).seconds - 3.5) < 0.01);
    clipp_player_rate(player, 2);
    assert(waitForPosition(player, 4).ended);

    // Re-enter the actual audio range after a seek through the silent tail.
    clipp_player_seek(player, 1);
    time = waitForPosition(player, 0.95);
    assert(time.seconds < 1.05 && !time.ended);
    clipp_player_rate(player, 1);
    assert(!waitForPosition(player, 1.1).ended);
    clipp_player_close(player);
}

int main(int argc, const char **argv) {
    @autoreleasepool {
        assert(argc == 4);
        void *renderer = clipp_context_create();
        void *player = clipp_player_open(argv[1], true, 0);
        assert(player && renderer);
        clipp_player_rate(player, 1);
        PlayerTime start = readFrame(player, renderer, 640, 0);
        assert(fabs(start.duration - 3) < 0.1 && start.audio == 2);
        clipp_player_rate(player, 0);
        assert(clipp_player_audio(player, 1));
        assert(!clipp_player_audio(player, 2));
        clipp_player_seek(player, 2.5);
        clipp_player_seek(player, 1.5);
        PlayerTime seek = readFrame(player, renderer, 960, 1);
        assert(fabs(seek.seconds - 1.5) < 0.06);
        clipp_player_volume(player, 50);
        clipp_player_muted(player, true);
        clipp_player_rate(player, 2);
        PlayerTime resumed = readFrame(player, renderer, 960, 1);
        assert(resumed.seconds > seek.seconds);
        clipp_player_close(player);
        clipp_context_release(renderer);
        checkAudioClock(argv[2], 2);
        checkAudioClock(argv[3], 0);
    }
}
