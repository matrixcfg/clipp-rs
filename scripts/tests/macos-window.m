// Run only on a disposable Mac desktop. ScreenCaptureKit can share a
// process's own windows without requesting access to any other application.
#import <Cocoa/Cocoa.h>
#import "capture.h"

@interface CLScreen (WindowTest)
- (BOOL)start:(SCContentFilter *)filter error:(char *)error;
- (void)stop;
@end

bool clipp_record_talk_pressed(uint16_t key) { return !key; }

static NSWindow *fixture(NSRect frame, NSColor *color) {
    NSWindow *window = [[NSWindow alloc] initWithContentRect:frame
        styleMask:NSWindowStyleMaskBorderless backing:NSBackingStoreBuffered defer:NO];
    window.releasedWhenClosed = NO;
    window.backgroundColor = color;
    window.hasShadow = NO;
    [window orderFrontRegardless];
    [window display];
    return window;
}

static void failWindow(NSString *reason) {
    fprintf(stderr, "Window capture failed: %s\n", reason.UTF8String);
    exit(1);
}

static int luma(CLScreen *screen) {
    id frame = screen.latest;
    CVPixelBufferRef image = (__bridge CVPixelBufferRef)frame;
    if (!image || CVPixelBufferGetWidth(image) != 320 || CVPixelBufferGetHeight(image) != 180 ||
        CVPixelBufferGetPixelFormatType(image) != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
        CVPixelBufferLockBaseAddress(image, kCVPixelBufferLock_ReadOnly)) return -1;
    const uint8_t *plane = CVPixelBufferGetBaseAddressOfPlane(image, 0);
    int result = plane ? plane[90 * CVPixelBufferGetBytesPerRowOfPlane(image, 0) + 160] : -1;
    CVPixelBufferUnlockBaseAddress(image, kCVPixelBufferLock_ReadOnly);
    return result;
}

static void checkWindow(SCContentFilter *filter, NSWindow *source, NSWindow *cover) {
    @autoreleasepool {
        CLScreen *screen = [CLScreen new];
        screen.settings = @{ @"width": @320, @"height": @180, @"fps": @30,
            @"cursor": @NO, @"system": @NO, @"microphone": @"" };
        char error[512] = {0};
        if (![screen start:filter error:error]) failWindow([NSString stringWithUTF8String:error]);
        // A black window overlaps the centre of a white one. An unfiltered
        // display crop would contain the black window at this pixel.
        int white = luma(screen);
        if (white < 205) failWindow([NSString stringWithFormat:@"Expected white, Y=%d", white]);
        dispatch_sync(dispatch_get_main_queue(), ^{
            source.backgroundColor = NSColor.redColor;
            [source display];
        });
        int red = 0;
        for (int attempt = 0; attempt < 100; ++attempt) {
            usleep(30000);
            red = luma(screen);
            if (red > 35 && red < 130) break;
        }
        if (red <= 35 || red >= 130) failWindow([NSString stringWithFormat:@"Expected red, Y=%d", red]);
        [screen stop];
        dispatch_async(dispatch_get_main_queue(), ^{
            [source close];
            [cover close];
            printf("ScreenCaptureKit isolated a changing window behind another window (Y=%d, %d)\n",
                   white, red);
            exit(0);
        });
    }
}

int main(void) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
        NSWindow *source = fixture(NSMakeRect(100, 100, 320, 180), NSColor.whiteColor);
        NSWindow *cover = fixture(NSMakeRect(180, 125, 160, 130), NSColor.blackColor);
        CGWindowID number = (CGWindowID)source.windowNumber;
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 25 * NSEC_PER_SEC),
            dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{ failWindow(@"Timed out"); });
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC), dispatch_get_main_queue(), ^{
            [SCShareableContent getCurrentProcessShareableContentWithCompletionHandler:
                ^(SCShareableContent *content, NSError *error) {
                if (!content) failWindow(error.localizedDescription ?: @"No process content");
                for (SCWindow *window in content.windows) {
                    if (window.windowID != number || window.owningApplication.processID != getpid())
                        continue;
                    SCContentFilter *filter = [[SCContentFilter alloc]
                        initWithDesktopIndependentWindow:window];
                    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
                        checkWindow(filter, source, cover);
                    });
                    return;
                }
                failWindow(@"Synthetic window was not returned to its owner");
            }];
        });
        [NSApp run];
    }
    return 1;
}
