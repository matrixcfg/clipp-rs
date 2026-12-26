#import <AppKit/AppKit.h>

uint32_t clipp_clipboard_sequence(void) {
    @autoreleasepool {
        return (uint32_t)NSPasteboard.generalPasteboard.changeCount;
    }
}

bool clipp_reduced_motion(void) {
    return NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion;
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
