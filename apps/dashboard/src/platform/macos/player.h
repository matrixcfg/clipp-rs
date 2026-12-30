#pragma once
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

// The caller owns both opaque references. Frame storage is borrowed only
// inside clipp_player_frame. No pixels or pointers cross an event-loop turn.
typedef uint8_t *(*AllocateFrame)(void *, uint32_t, uint32_t);
typedef struct {
    double seconds;
    double duration;
    uint32_t audio;
    bool seeking;
    bool ended;
} PlayerTime;

void *clipp_context_create(void);
void clipp_context_release(void *context);
void *clipp_player_open(const char *file, bool muted, uint8_t volume);
void clipp_player_close(void *player);
int clipp_player_time(void *player, PlayerTime *time);
size_t clipp_player_error(void *player, char *message, size_t capacity);
int clipp_player_frame(void *player, void *context, uint32_t width, uint32_t height,
                       AllocateFrame allocate, void *destination);
void clipp_player_seek(void *player, double seconds);
void clipp_player_rate(void *player, float rate);
void clipp_player_muted(void *player, bool muted);
void clipp_player_volume(void *player, uint8_t volume);
bool clipp_player_audio(void *player, uint32_t track);
void clipp_player_use_audio(void *player, double duration, uint32_t tracks);
