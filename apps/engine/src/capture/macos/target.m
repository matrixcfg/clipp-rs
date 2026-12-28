#import <Cocoa/Cocoa.h>
#import <libproc.h>

// Nothing in the polling path may raise a permission dialog.
bool clipp_screen_access(void) {
    return CGPreflightScreenCaptureAccess();
}

bool clipp_request_screen_access(void) {
    @autoreleasepool {
        return clipp_screen_access() || CGRequestScreenCaptureAccess();
    }
}

typedef struct {
    uint32_t id;
    uint8_t uuid[16];
    uint32_t width, height;
} DisplayInfo;

static bool displayUUID(CGDirectDisplayID display, uint8_t *bytes) {
    CFUUIDRef id = CGDisplayCreateUUIDFromDisplayID(display);
    if (!id) return false;
    CFUUIDBytes uuid = CFUUIDGetUUIDBytes(id);
    CFRelease(id);
    memcpy(bytes, &uuid, sizeof(uuid));
    return true;
}

size_t clipp_displays(DisplayInfo *items, size_t capacity) {
    CGDirectDisplayID ids[32];
    uint32_t count = 0;
    if (CGGetActiveDisplayList(32, ids, &count) != kCGErrorSuccess) return 0;
    size_t written = 0;
    for (size_t i = 0; i < count && written < capacity; ++i) {
        CGDirectDisplayID display = ids[i];
        if (!display || !displayUUID(display, items[written].uuid)) continue;
        items[written].id = display;
        CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display);
        items[written].width = mode ? CGDisplayModeGetPixelWidth(mode) : CGDisplayPixelsWide(display);
        items[written].height = mode ? CGDisplayModeGetPixelHeight(mode) : CGDisplayPixelsHigh(display);
        if (mode) CGDisplayModeRelease(mode);
        ++written;
    }
    return written;
}

bool clipp_display_matches(uint32_t display, const uint8_t *expected) {
    uint8_t uuid[16];
    return CGDisplayIsActive(display) && displayUUID(display, uuid) &&
           memcmp(uuid, expected, sizeof(uuid)) == 0;
}

static uint64_t started(pid_t pid) {
    struct proc_bsdinfo info = {};
    if (pid <= 0 || proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, sizeof(info)) != sizeof(info))
        return 0;
    return info.pbi_start_tvsec * 1000000ULL + info.pbi_start_tvusec;
}

static NSArray *windows(CGWindowListOption options, CGWindowID window) {
    return CFBridgingRelease(CGWindowListCopyWindowInfo(options, window));
}

static bool eligible(NSDictionary *entry, CGRect *bounds) {
    return [entry[(__bridge NSString *)kCGWindowLayer] intValue] == 0 &&
           [entry[(__bridge NSString *)kCGWindowAlpha] doubleValue] > 0 &&
           CGRectMakeWithDictionaryRepresentation(
               (__bridge CFDictionaryRef)entry[(__bridge NSString *)kCGWindowBounds], bounds) &&
           bounds->size.width >= 64 && bounds->size.height >= 64;
}

bool clipp_window_matches(uint32_t window, pid_t pid, uint64_t launch) {
    @autoreleasepool {
        if (!window || !launch || started(pid) != launch || !clipp_screen_access()) return false;
        NSDictionary *entry = windows(kCGWindowListOptionIncludingWindow, window).firstObject;
        return [entry[(__bridge NSString *)kCGWindowNumber] unsignedIntValue] == window &&
               [entry[(__bridge NSString *)kCGWindowOwnerPID] intValue] == pid &&
               [entry[(__bridge NSString *)kCGWindowLayer] intValue] == 0;
    }
}

// Use the WindowServer's front-to-back order. A display sample only needs
// one executable, while the picker needs all eligible windows and titles.
typedef void (*Visitor)(void *, uint32_t, pid_t, uint64_t, const char *, const char *);

bool clipp_windows(void *context, Visitor visit, uint32_t display) {
    @autoreleasepool {
        if (!clipp_screen_access()) return false;
        NSArray *list = windows(kCGWindowListOptionOnScreenOnly |
                                kCGWindowListExcludeDesktopElements, kCGNullWindowID);
        if (!list) return false;
        CGRect screen = display ? CGDisplayBounds(display) : CGRectNull;
        for (NSDictionary *entry in list) {
            CGRect frame;
            if (!eligible(entry, &frame)) continue;
            if (display && !CGRectIntersectsRect(frame, screen)) continue;
            uint32_t window = [entry[(__bridge NSString *)kCGWindowNumber] unsignedIntValue];
            pid_t pid = [entry[(__bridge NSString *)kCGWindowOwnerPID] intValue];
            if (!window || pid == getpid() || pid <= 0) continue;
            char path[PROC_PIDPATHINFO_MAXSIZE] = {};
            uint64_t launch = started(pid);
            if (!launch || proc_pidpath(pid, path, sizeof(path)) <= 0) continue;
            NSString *owner = entry[(__bridge NSString *)kCGWindowOwnerName] ?: @"";
            NSString *title = entry[(__bridge NSString *)kCGWindowName];
            NSString *label = title.length && ![title isEqual:owner]
                ? [NSString stringWithFormat:@"%@ — %@", owner, title] : owner;
            visit(context, window, pid, launch, path, label.UTF8String ?: "");
            if (display) break;
        }
        return true;
    }
}

bool clipp_process_path(pid_t pid, uint64_t launch, char *path, uint32_t size) {
    return launch && started(pid) == launch && proc_pidpath(pid, path, size) > 0 &&
           started(pid) == launch;
}
