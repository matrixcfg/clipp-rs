// Inspect the recorder's own menu without exposing test hooks in the engine.
#import "desktop.m"
#include <assert.h>

static const int expected[] = {-2, 4, 0, 1, 2, 1, -1};
static size_t delivered;

static bool receive(const void *queue, int event) {
    assert(NSThread.isMainThread && queue == expected);
    assert(delivered < sizeof(expected) / sizeof(expected[0]));
    assert(event == expected[delivered]);
    ++delivered;
    return true;
}

static NSMenuItem *entry(NSString *title) {
    NSMenuItem *item = [menu.item.menu itemWithTitle:title];
    assert(item && item.target == menu && item.keyEquivalent.length == 0);
    return item;
}

static void choose(NSString *title) {
    NSMenuItem *item = entry(title);
    assert(item.enabled);
    size_t before = delivered;
    [menu.item.menu performActionForItemAtIndex:[menu.item.menu indexOfItem:item]];
    assert(delivered == before + 1);
}

static void checkState(bool active, bool recording) {
    assert(NSThread.isMainThread && menu && NSApp.delegate == menu);
    assert(NSApp.activationPolicy == NSApplicationActivationPolicyAccessory);
    assert(menu.item.button.image && !menu.item.menu.autoenablesItems);
    assert(entry(@"Save replay").enabled == active);
    assert(entry(@"Add bookmark").enabled == recording);
    assert(entry(recording ? @"Stop recording" : @"Record session").enabled);
}

// Match the recorder's worker thread. Each synchronous inspection follows
// the corresponding asynchronous menu update on AppKit's main queue.
static void runController(void) {
    @autoreleasepool {
        clipp_menu_open(receive, expected);
        dispatch_sync(dispatch_get_main_queue(), ^{
            checkState(false, false);
            choose(@"Open clipp-rs");
            choose(@"Take screenshot");
        });
        clipp_menu_state(true, false);
        dispatch_sync(dispatch_get_main_queue(), ^{
            checkState(true, false);
            choose(@"Save replay");
            choose(@"Record session");
        });
        clipp_menu_state(true, true);
        dispatch_sync(dispatch_get_main_queue(), ^{
            checkState(true, true);
            choose(@"Add bookmark");
            choose(@"Stop recording");
        });
        clipp_menu_state(false, false);
        dispatch_sync(dispatch_get_main_queue(), ^{
            checkState(false, false);
            choose(@"Quit clipp-rs");
        });
        clipp_menu_close();
        clipp_app_stop();
    }
}

int main(void) {
    @autoreleasepool {
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 20 * NSEC_PER_SEC),
            dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
                fprintf(stderr, "Timed out waiting for the recorder menu to shut down\n");
                exit(1);
            });
        NSNotificationCenter *center = NSNotificationCenter.defaultCenter;
        id observer = [center addObserverForName:NSApplicationDidFinishLaunchingNotification
            object:nil queue:nil usingBlock:^(NSNotification *notice) {
                (void)notice;
                dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
                    runController();
                });
            }];
        clipp_app_run();
        [center removeObserver:observer];
        assert(delivered == sizeof(expected) / sizeof(expected[0]));
        assert(!menu && !NSApp.delegate && !eventQueue && !sendEvent);
        assert(!handler && !nextID);
        printf("AppKit delivered %zu menu actions and returned from the recorder event loop\n",
               delivered);
    }
}
