#import <Cocoa/Cocoa.h>
#import <Carbon/Carbon.h>
#import <ServiceManagement/ServiceManagement.h>
#import <UserNotifications/UserNotifications.h>

// All menu and hotkey state is confined to the AppKit thread. Never install a
// global event tap or observe unrelated keystrokes.
typedef bool (*SendEvent)(const void *, int);
static SendEvent sendEvent;
static const void *eventQueue;
static bool terminating;
// Carbon uses zero-based slots. Menu-only actions must stay outside that range.
enum { quitAction = -1, openAction = -2, slotCount = 10, signature = 0x434c4950 };

@interface RecorderMenu : NSObject <NSApplicationDelegate>
@property (strong) NSStatusItem *item;
@end

@implementation RecorderMenu
- (void)add:(NSString *)title action:(NSInteger)action enabled:(BOOL)enabled {
    NSMenuItem *entry = [self.item.menu addItemWithTitle:title
                                         action:@selector(choose:) keyEquivalent:@""];
    entry.tag = action;
    entry.target = self;
    entry.enabled = enabled;
}

- (void)choose:(NSMenuItem *)sender {
    if (!sendEvent(eventQueue, (int)sender.tag)) NSBeep();
}

- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)app {
    // Login session shutdown must give pending saves the same drain as Quit.
    if (!terminating) terminating = sendEvent(eventQueue, quitAction);
    return terminating ? NSTerminateLater : NSTerminateCancel;
}
@end

static RecorderMenu *menu;

void clipp_app_run(void) {
    @autoreleasepool {
        [NSApplication.sharedApplication setActivationPolicy:NSApplicationActivationPolicyAccessory];
        [NSApp run];
    }
}

void clipp_app_stop(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (terminating) [NSApp replyToApplicationShouldTerminate:YES];
        [NSApp stop:nil];
        // stop: does not wake a run loop waiting for the next event.
        [NSApp postEvent:[NSEvent otherEventWithType:NSEventTypeApplicationDefined
                            location:NSZeroPoint modifierFlags:0 timestamp:0 windowNumber:0
                            context:nil subtype:0 data1:0 data2:0] atStart:YES];
    });
}

typedef struct {
    UInt32 key, modifiers, identifier;
    EventHotKeyRef ref;
} Binding;
static Binding bindings[slotCount];
static EventHandlerRef handler;
static UInt32 nextID;

static OSStatus hotkey(EventHandlerCallRef call, EventRef event, void *context) {
    (void)call;
    (void)context;
    EventHotKeyID key;
    OSStatus status = GetEventParameter(event, kEventParamDirectObject, typeEventHotKeyID,
                                        NULL, sizeof(key), NULL, &key);
    if (status != noErr || key.signature != signature) return eventNotHandledErr;
    for (int i = 0; i < slotCount; ++i) {
        if (bindings[i].ref && bindings[i].identifier == key.id) {
            sendEvent(eventQueue, i);
            return noErr;
        }
    }
    return eventNotHandledErr;
}

static UInt32 virtualKey(UInt32 trigger) {
    static const UInt32 functions[] = {
        kVK_F1, kVK_F2, kVK_F3, kVK_F4, kVK_F5, kVK_F6, kVK_F7, kVK_F8, kVK_F9,
        kVK_F10, kVK_F11, kVK_F12, kVK_F13, kVK_F14, kVK_F15, kVK_F16, kVK_F17,
        kVK_F18, kVK_F19, kVK_F20,
    };
    if (trigger > 0 && trigger <= 20) return functions[trigger - 1];
    // Resolve the same unmodified letter the dashboard recorded, including
    // layouts where the physical position differs from ANSI QWERTY.
    TISInputSourceRef source = TISCopyCurrentASCIICapableKeyboardLayoutInputSource();
    if (!source) return UINT32_MAX;
    CFDataRef data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
    UInt32 result = UINT32_MAX;
    if (data) {
        const UCKeyboardLayout *layout = (const UCKeyboardLayout *)CFDataGetBytePtr(data);
        for (UInt16 code = 0; code < 64; ++code) {
            UInt32 dead = 0;
            UniChar text[4];
            UniCharCount length;
            OSStatus status = UCKeyTranslate(layout, code, kUCKeyActionDisplay, 0,
                LMGetKbdType(), kUCKeyTranslateNoDeadKeysMask, &dead, 4, &length, text);
            if (status != noErr || length != 1) continue;
            UniChar c = text[0];
            if (c >= 'a' && c <= 'z') c -= 'a' - 'A';
            if (c == trigger) {
                result = code;
                break;
            }
        }
    }
    CFRelease(source);
    return result;
}

static int rebind(const uint32_t *keys) {
    if (!handler) return -1;
    Binding next[slotCount] = {0};
    bool added[slotCount] = {0}, reused[slotCount] = {0};
    for (int i = 0; i < slotCount; ++i) {
        if (!keys[i]) continue;
        UInt32 key = virtualKey(keys[i] & 255);
        UInt32 modifiers = ((keys[i] & 0x100) ? controlKey : 0)
                         | ((keys[i] & 0x200) ? optionKey : 0)
                         | ((keys[i] & 0x400) ? shiftKey : 0)
                         | ((keys[i] & 0x800) ? cmdKey : 0);
        for (int j = 0; j < slotCount; ++j) {
            Binding old = bindings[j];
            if (old.ref && old.key == key && old.modifiers == modifiers && !reused[j]) {
                next[i] = old;
                reused[j] = true;
                break;
            }
        }
        if (next[i].ref) continue;
        EventHotKeyID identifier = {signature, ++nextID};
        EventHotKeyRef ref;
        if (key == UINT32_MAX || RegisterEventHotKey(key, modifiers, identifier,
                              GetApplicationEventTarget(), 0, &ref) != noErr) {
            // Leave all prior registrations intact on conflict.
            for (int j = 0; j < i; ++j) if (added[j]) UnregisterEventHotKey(next[j].ref);
            return i + 1;
        }
        added[i] = true;
        next[i] = (Binding){key, modifiers, identifier.id, ref};
    }
    for (int i = 0; i < slotCount; ++i) {
        if (bindings[i].ref && !reused[i]) UnregisterEventHotKey(bindings[i].ref);
    }
    memcpy(bindings, next, sizeof(next));
    return 0;
}

int clipp_menu_keys(const uint32_t *keys) {
    __block int result;
    dispatch_sync(dispatch_get_main_queue(), ^{ result = rebind(keys); });
    return result;
}

// Return the session counter only while the selected input is held. Bracket
// the state read so a transition racing it cannot straddle two observations.
uint32_t clipp_talk_events(uint16_t key) {
    CGEventSourceStateID session = kCGEventSourceStateCombinedSessionState;
    CGEventType type = kCGEventFlagsChanged;
    CGKeyCode code = 0;
    switch (key) {
        case 0xa3: code = kVK_RightControl; break;
        case 0xa5: code = kVK_RightOption; break;
        case 4: type = kCGEventOtherMouseDown; break;
        default: return 0;
    }
    uint32_t before = CGEventSourceCounterForEventType(session, type);
    bool down = type == kCGEventFlagsChanged
        ? CGEventSourceKeyState(session, code)
        : CGEventSourceButtonState(session, kCGMouseButtonCenter);
    return down && before == CGEventSourceCounterForEventType(session, type) ? before : 0;
}

void clipp_menu_open(SendEvent callback, const void *events) {
    dispatch_sync(dispatch_get_main_queue(), ^{
        sendEvent = callback;
        eventQueue = events;
        menu = [RecorderMenu new];
        NSApp.delegate = menu;
        menu.item = [NSStatusBar.systemStatusBar statusItemWithLength:NSSquareStatusItemLength];
        menu.item.button.image = [NSImage imageWithSystemSymbolName:@"video"
                                         accessibilityDescription:@"clipp-rs"];
        menu.item.button.toolTip = @"clipp-rs";
        menu.item.menu = [NSMenu new];
        menu.item.menu.autoenablesItems = NO;
        [menu add:@"Open clipp-rs" action:openAction enabled:YES];
        [menu add:@"Save replay" action:0 enabled:NO];
        [menu add:@"Record session" action:1 enabled:YES];
        [menu add:@"Add bookmark" action:2 enabled:NO];
        [menu add:@"Take screenshot" action:4 enabled:YES];
        [menu.item.menu addItem:NSMenuItem.separatorItem];
        [menu add:@"Quit clipp-rs" action:quitAction enabled:YES];
        EventTypeSpec pressed = {kEventClassKeyboard, kEventHotKeyPressed};
        InstallEventHandler(GetApplicationEventTarget(), hotkey, 1, &pressed, NULL, &handler);
    });
}

void clipp_menu_state(bool active, bool recording) {
    dispatch_async(dispatch_get_main_queue(), ^{
        [menu.item.menu itemWithTag:0].enabled = active;
        [menu.item.menu itemWithTag:1].title = recording ? @"Stop recording" : @"Record session";
        [menu.item.menu itemWithTag:2].enabled = recording;
        NSString *symbol = recording ? @"record.circle" : (active ? @"video.fill" : @"video");
        menu.item.button.image = [NSImage imageWithSystemSymbolName:symbol
                                         accessibilityDescription:@"clipp-rs"];
    });
}

void clipp_menu_close(void) {
    dispatch_sync(dispatch_get_main_queue(), ^{
        const uint32_t empty[slotCount] = {0};
        rebind(empty);
        if (handler) RemoveEventHandler(handler);
        handler = NULL;
        [NSStatusBar.systemStatusBar removeStatusItem:menu.item];
        NSApp.delegate = nil;
        menu = nil;
        eventQueue = NULL;
        sendEvent = NULL;
    });
}

void clipp_menu_sound(void) {
    dispatch_async(dispatch_get_main_queue(), ^{ [[NSSound soundNamed:@"Pop"] play]; });
}

static SMAppService *loginAgent(void) {
    return [SMAppService agentServiceWithPlistName:@"com.github.ohne-b.clipp-rs.plist"];
}

static bool packaged(void) {
    NSBundle *bundle = NSBundle.mainBundle;
    return [bundle.bundleURL.pathExtension isEqualToString:@"app"] && bundle.bundleIdentifier.length;
}

bool clipp_check_application(const char *path) {
    @autoreleasepool {
        NSBundle *bundle = NSBundle.mainBundle;
        NSURL *expected = [NSURL fileURLWithFileSystemRepresentation:path isDirectory:YES relativeToURL:nil];
        if (!packaged() || ![bundle.bundleURL.URLByResolvingSymlinksInPath.path
                                isEqualToString:expected.URLByResolvingSymlinksInPath.path]) return false;
        for (NSString *key in @[@"NSScreenCaptureUsageDescription", @"NSAudioCaptureUsageDescription",
                                @"NSMicrophoneUsageDescription"]) {
            if (![[bundle objectForInfoDictionaryKey:key] length]) return false;
        }
        return true;
    }
}

static int loginState(SMAppService *agent) {
    if (!agent) return -1;
    switch (agent.status) {
        case SMAppServiceStatusNotRegistered: return 0;
        case SMAppServiceStatusEnabled: return 1;
        case SMAppServiceStatusRequiresApproval: return 2;
        default: return -1;
    }
}

int clipp_login_state(void) {
    @autoreleasepool {
        return packaged() ? loginState(loginAgent()) : -1;
    }
}

bool clipp_login_set(bool enabled) {
    @autoreleasepool {
        if (!packaged()) return false;
        SMAppService *agent = loginAgent();
        // System Settings may have changed this service since the last status read.
        int state = loginState(agent);
        if (state < 0) return false;
        if (enabled == (state != 0)) return true;
        return enabled ? [agent registerAndReturnError:nil] : [agent unregisterAndReturnError:nil];
    }
}

void clipp_menu_notice(const char *text) {
    @autoreleasepool {
        // A standalone development executable has no notification identity.
        if (!packaged()) return;
        NSString *body = [NSString stringWithUTF8String:text];
        UNUserNotificationCenter *center = UNUserNotificationCenter.currentNotificationCenter;
        [center requestAuthorizationWithOptions:UNAuthorizationOptionAlert
             completionHandler:^(BOOL granted, NSError *error) {
            (void)error;
            if (!granted) return;
            UNMutableNotificationContent *content = [UNMutableNotificationContent new];
            content.title = @"clipp-rs";
            content.body = body;
            UNNotificationRequest *request = [UNNotificationRequest
                requestWithIdentifier:NSUUID.UUID.UUIDString content:content trigger:nil];
            [center addNotificationRequest:request withCompletionHandler:nil];
        }];
    }
}
