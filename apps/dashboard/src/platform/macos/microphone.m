#import <AVFoundation/AVFoundation.h>

// A test only reads channel power from the selected input. No samples are
// written to disk or sent to the recorder.
@interface MicMeter : NSObject <AVCaptureAudioDataOutputSampleBufferDelegate>
@property (strong) AVCaptureSession *session;
@property (strong) dispatch_queue_t queue;
@property (atomic) BOOL cancelled;
@property (atomic) int level;
@end

@implementation MicMeter
- (void)start:(NSString *)identifier {
    if (self.cancelled) return;
    AVCaptureDevice *device = [identifier isEqualToString:@"default"]
        ? [AVCaptureDevice defaultDeviceWithMediaType:AVMediaTypeAudio]
        : [AVCaptureDevice deviceWithUniqueID:identifier];
    if (!device || ![device hasMediaType:AVMediaTypeAudio]) {
        self.level = -1;
        return;
    }
    AVCaptureDeviceInput *input = [AVCaptureDeviceInput deviceInputWithDevice:device error:nil];
    AVCaptureAudioDataOutput *output = [AVCaptureAudioDataOutput new];
    self.session = [AVCaptureSession new];
    if (!input || ![self.session canAddInput:input]) {
        self.level = -1;
        return;
    }
    [self.session addInput:input];
    if (![self.session canAddOutput:output]) {
        self.level = -1;
        return;
    }
    [self.session addOutput:output];
    [output setSampleBufferDelegate:self queue:self.queue];
    if (!self.cancelled) [self.session startRunning];
    if (!self.session.running) self.level = -1;
}

- (void)captureOutput:(AVCaptureOutput *)output didOutputSampleBuffer:(CMSampleBufferRef)sample
       fromConnection:(AVCaptureConnection *)connection {
    float level = 0;
    for (AVCaptureAudioChannel *channel in connection.audioChannels) {
        level = fmaxf(level, powf(10, channel.peakHoldLevel / 20));
    }
    self.level = (int)roundf(fminf(level, 1) * 100);
}
@end

void *clipp_meter_open(const char *device) {
    @autoreleasepool {
        MicMeter *meter = [MicMeter new];
        meter.queue = dispatch_queue_create("clipp.microphone-test", DISPATCH_QUEUE_SERIAL);
        meter.level = 101;
        NSString *identifier = [NSString stringWithUTF8String:device];
        if (![NSBundle.mainBundle objectForInfoDictionaryKey:@"NSMicrophoneUsageDescription"]) {
            meter.level = -3;
        } else {
            [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio completionHandler:^(BOOL granted) {
                if (!granted) {
                    meter.level = -2;
                    return;
                }
                dispatch_async(meter.queue, ^{ [meter start:identifier]; });
            }];
        }
        return (__bridge_retained void *)meter;
    }
}

int clipp_meter_level(void *handle) {
    return ((__bridge MicMeter *)handle).level;
}

void clipp_meter_close(void *handle) {
    MicMeter *meter = (__bridge_transfer MicMeter *)handle;
    meter.cancelled = YES;
    dispatch_async(meter.queue, ^{
        [meter.session stopRunning];
        meter.session = nil;
    });
}
