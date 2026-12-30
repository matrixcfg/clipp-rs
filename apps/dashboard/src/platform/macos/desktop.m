#import <AppKit/AppKit.h>

bool clipp_reduced_motion(void) {
    return NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion;
}

@interface ClippFileDragSource : NSObject <NSDraggingSource>
@end

@implementation ClippFileDragSource
- (NSDragOperation)draggingSession:(NSDraggingSession *)session
    sourceOperationMaskForDraggingContext:(NSDraggingContext)context {
    return context == NSDraggingContextOutsideApplication ? NSDragOperationCopy : NSDragOperationNone;
}
@end

bool clipp_drag_file(const char *path) {
    @autoreleasepool {
        NSEvent *event = NSApp.currentEvent;
        if (event.type != NSEventTypeLeftMouseDragged) return false;
        NSView *view = event.window.contentView;
        if (!view) return false;
        NSURL *url = [NSURL fileURLWithFileSystemRepresentation:path isDirectory:NO relativeToURL:nil];
        NSDraggingItem *item = [[NSDraggingItem alloc] initWithPasteboardWriter:url];
        NSPoint point = [view convertPoint:event.locationInWindow fromView:nil];
        [item setDraggingFrame:NSMakeRect(point.x - 24, point.y - 24, 48, 48)
                      contents:[NSWorkspace.sharedWorkspace iconForFile:url.path]];
        // The session outlives the initiating mouse event. Keep its source alive.
        static ClippFileDragSource *source;
        if (!source) source = [ClippFileDragSource new];
        return [view beginDraggingSessionWithItems:@[item] event:event source:source] != nil;
    }
}

size_t clipp_bundle_executable(const char *path, uint8_t *buffer, size_t capacity) {
    @autoreleasepool {
        NSURL *url = [NSURL fileURLWithFileSystemRepresentation:path isDirectory:YES relativeToURL:nil];
        NSURL *executable = [NSBundle bundleWithURL:url].executableURL;
        if (!executable) return 0;
        const char *name = executable.fileSystemRepresentation;
        if (!name) return 0;
        size_t length = strlen(name);
        if (length > capacity) return 0;
        memcpy(buffer, name, length);
        return length;
    }
}

void clipp_macos_version(int32_t *version) {
    @autoreleasepool {
        NSOperatingSystemVersion os = NSProcessInfo.processInfo.operatingSystemVersion;
        version[0] = (int32_t)os.majorVersion;
        version[1] = (int32_t)os.minorVersion;
        version[2] = (int32_t)os.patchVersion;
    }
}
