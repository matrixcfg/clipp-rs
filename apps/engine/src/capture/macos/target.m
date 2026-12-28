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

static bool windowInteger(CFDictionaryRef row, CFStringRef key, int64_t *value) {
    CFNumberRef number = CFDictionaryGetValue(row, key);
    return number && CFGetTypeID(number) == CFNumberGetTypeID() &&
           !CFNumberIsFloatType(number) && CFNumberGetValue(number, kCFNumberSInt64Type, value);
}

// A failed capture check is not evidence that the game exited. Only an
// unambiguous snapshot can retire a binding after a stream interruption.
static bool gameWindowGone(uint32_t window, pid_t pid, uint64_t launch,
                           CFArrayRef list, uint64_t currentLaunch, bool permitted) {
    if (!permitted || !list || !window || pid <= 0 || !launch) return false;
    int64_t owner = 0;
    CFIndex count = CFArrayGetCount(list);
    for (CFIndex i = 0; i < count; ++i) {
        CFDictionaryRef row = CFArrayGetValueAtIndex(list, i);
        int64_t number, layer;
        if (!row || CFGetTypeID(row) != CFDictionaryGetTypeID() ||
            !windowInteger(row, kCGWindowNumber, &number) || number <= 0 || number > UINT32_MAX)
            return false;
        if (number != window) continue;
        // A second row with the same window ID makes the owner ambiguous.
        if (owner != 0 || !windowInteger(row, kCGWindowOwnerPID, &owner) || owner <= 0 ||
            owner > INT32_MAX || !windowInteger(row, kCGWindowLayer, &layer) || layer != 0)
            return false;
    }
    // Missing ID, a different owner, or a reused PID with a known start time.
    return owner != pid || (currentLaunch != 0 && currentLaunch != launch);
}

bool clipp_game_window_gone(uint32_t window, pid_t pid, uint64_t launch) {
    if (!clipp_screen_access()) return false;
    // Include minimized windows. The picker filters and its row cap do not apply.
    CFArrayRef list = CGWindowListCopyWindowInfo(kCGWindowListOptionAll, kCGNullWindowID);
    if (!list) return false;
    uint64_t current = started(pid);
    bool gone = gameWindowGone(window, pid, launch, list, current, clipp_screen_access());
    CFRelease(list);
    return gone;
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

bool clipp_game_window_fixture(void) {
    @autoreleasepool {
        NSString *number = (__bridge NSString *)kCGWindowNumber;
        NSString *owner = (__bridge NSString *)kCGWindowOwnerPID;
        NSString *layer = (__bridge NSString *)kCGWindowLayer;
        NSDictionary *other = @{number: @1, owner: @3, layer: @0};
        NSDictionary *game = @{number: @8, owner: @3, layer: @0};
        NSDictionary *minimized = @{number: @8, owner: @3, layer: @0,
                                    (__bridge NSString *)kCGWindowIsOnscreen: @NO};
        bool (^gone)(NSArray *, uint64_t, bool) = ^bool(NSArray *list, uint64_t stamp, bool access) {
            return gameWindowGone(8, 3, 42, (__bridge CFArrayRef)list, stamp, access);
        };
        // A failed process read followed by a live match must pause on the first read.
        if (gone(@[game], 0, true) || gone(@[game], 42, true) ||
            gone(@[other, minimized], 42, true) || gone(nil, 42, true) || gone(@[other], 42, false))
            return false;
        for (NSArray *invalid in @[
            @[@"8"], @[other, @{}], @[@{number: @"8", owner: @4, layer: @0}],
            @[@{number: @8, layer: @0}], @[@{number: @8, owner: @0, layer: @0}],
            @[@{number: @8, owner: @3}], @[@{number: @8, owner: @3, layer: @1}],
            @[game, game]
        ]) {
            if (gone(invalid, 43, true)) return false;
        }
        return gone(@[], 0, true) && gone(@[other], 0, true) &&
               gone(@[@{number: @8, owner: @4, layer: @0}], 0, true) && gone(@[game], 43, true);
    }
}
