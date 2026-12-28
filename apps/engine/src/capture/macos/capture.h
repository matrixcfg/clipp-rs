#pragma once

#import <AVFoundation/AVFoundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <VideoToolbox/VideoToolbox.h>

#include <errno.h>
#include <unistd.h>

// All bridge calls are synchronous. Completion handlers own their results and
// never retain Rust pointers, including when a wait expires.
static inline int clipp_failure(char *error, NSString *message) {
    strlcpy(error, (message ?: @"Capture failed").UTF8String, 512);
    return -1;
}

static inline bool clipp_wait(dispatch_semaphore_t done, unsigned seconds) {
    return dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW,
                                                       seconds * NSEC_PER_SEC)) == 0;
}

static inline int clipp_write_all(int fd, const uint8_t *data, size_t length) {
    while (length) {
        ssize_t written = write(fd, data, length);
        if (written < 0 && errno == EINTR) continue;
        if (written <= 0) return written < 0 ? errno : EIO;
        data += written;
        length -= written;
    }
    return 0;
}

bool clipp_filter_png(SCContentFilter *filter, int fd, char *error);

typedef struct {
    id image;
    uint64_t sequence;
    CMTime published;
} CLVideoFrame;

@interface CLVideoWriter : NSObject
- (instancetype)initWithSettings:(NSDictionary *)settings hardware:(BOOL)hardware
                           error:(char *)error;
- (void)startAt:(CMTime)origin frame:(CLVideoFrame)frame;
- (CLVideoFrame)selectFrame:(CLVideoFrame)latest at:(CMTime *)pts;
- (int)writeFrame:(CLVideoFrame)frame at:(CMTime)pts to:(int)fd error:(char *)error;
@end

@interface CLCaptureAudio : NSObject <SCStreamOutput>
- (BOOL)configure:(SCStreamConfiguration *)config settings:(NSDictionary *)settings
           filter:(SCContentFilter *)filter error:(char *)error;
- (BOOL)attach:(SCStream *)screen error:(char *)error;
- (BOOL)startTaps:(SCShareableContent *)content owner:(pid_t)owner error:(char *)error;
- (void)stop;
- (NSString *)failure;
@end

// The native owner is retained for the lifetime of the Rust Input. Its sole
// video writer is replaced only after the previous writer thread has exited.
@interface CLScreen : NSObject <SCStreamOutput, SCStreamDelegate>
@property(nonatomic, strong) SCStream *stream;
@property(nonatomic, strong) CLCaptureAudio *audio;
@property(nonatomic, strong) NSDictionary *settings;
@property(nonatomic, strong) CLVideoWriter *writer;
@property(nonatomic, strong) dispatch_semaphore_t ready;
@property(atomic, readonly) id latest;
@property(atomic, copy) NSString *failure;
@end
