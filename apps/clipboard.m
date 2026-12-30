#import <AppKit/AppKit.h>

uint32_t clipp_clipboard_sequence(void) {
    @autoreleasepool {
        return (uint32_t)NSPasteboard.generalPasteboard.changeCount;
    }
}
