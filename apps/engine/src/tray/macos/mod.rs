//! AppKit lives on the process main thread. The recorder owns the event queue
//! and never waits on the dashboard for menu actions or shortcuts.
pub(crate) mod autostart;
pub(crate) use autostart::check_application;

use super::{Chord, Trigger, bindings};
use crate::{capture::WindowOffers, runtime::Event};
use anyhow::{Result, ensure};
use std::{
    cell::Cell,
    ffi::{CString, c_void},
    os::unix::net::UnixDatagram,
    sync::mpsc::SyncSender,
    thread,
};

// Carbon reports individual registration conflicts and preserves the other keys.
pub(super) const SHORTCUTS: super::ShortcutRules = super::ShortcutRules {
    partial_registration: true,
    last_function: 20,
    help: "Use Control, Option, Shift or Command with a letter, digit or F1–F20 (F12 is reserved)",
    aliases: &[("CMD", "SUPER"), ("COMMAND", "SUPER"), ("OPTION", "ALT")],
};

unsafe extern "C" {
    fn clipp_app_run();
    fn clipp_app_stop();
    fn clipp_menu_open(send: extern "C" fn(*const c_void, i32) -> bool, events: *const c_void);
    fn clipp_menu_close();
    fn clipp_menu_state(active: bool, recording: bool);
    fn clipp_menu_keys(keys: *const u32) -> i32;
    fn clipp_menu_notice(text: *const std::ffi::c_char);
    fn clipp_menu_sound();
    fn clipp_talk_events(key: u16) -> u32;
}

pub(crate) fn run(controller: fn() -> Result<()>) -> Result<()> {
    if clipp_protocol::scope()? != "app" {
        return controller();
    }
    struct Stop;
    impl Drop for Stop {
        fn drop(&mut self) {
            // Also wake AppKit when startup fails or a worker unwinds.
            unsafe { clipp_app_stop() };
        }
    }
    let worker = thread::Builder::new()
        .name("recorder".into())
        .spawn(move || {
            let _stop = Stop;
            controller()
        })?;
    unsafe { clipp_app_run() };
    worker
        .join()
        .unwrap_or_else(|e| std::panic::resume_unwind(e))
}

pub(crate) struct Tray {
    pub(crate) windows: WindowOffers,
    events: Option<Box<SyncSender<Event>>>,
    state: Cell<(bool, bool)>,
    shortcuts: Shortcuts,
}

extern "C" fn send(events: *const c_void, action: i32) -> bool {
    let event = match action {
        0 => Event::Save,
        1 => Event::Toggle,
        2 => Event::Bookmark,
        3 => Event::SaveAndBookmark,
        4 => Event::Screenshot,
        5..=7 => Event::AlternateReplay((action - 5) as usize),
        8 => Event::SaveAndCopy,
        9 => Event::QuickPreview(None),
        -1 => Event::Quit,
        -2 => {
            if let Ok(mut command) = clipp_protocol::installation::dashboard_command()
                && let Ok(mut child) = command.spawn()
            {
                let _ = thread::Builder::new().spawn(move || child.wait());
                return true;
            }
            return false;
        }
        _ => return false,
    };
    // The main queue only calls us between menu_open and menu_close, which
    // synchronously removes both the delegate and the Carbon event handler.
    unsafe { &*events.cast::<SyncSender<Event>>() }
        .try_send(event)
        .is_ok()
}

pub(crate) fn spawn(events: SyncSender<Event>) -> Result<Tray> {
    let events = (clipp_protocol::scope()? == "app").then(|| Box::new(events));
    if let Some(sender) = &events {
        unsafe { clipp_menu_open(send, std::ptr::from_ref(&**sender).cast()) };
    }
    Ok(Tray {
        windows: WindowOffers::default(),
        events,
        state: Cell::default(),
        shortcuts: Shortcuts::default(),
    })
}

// The low byte is either a function key number or an ASCII letter/digit.
fn shortcut(key: Chord) -> u32 {
    let trigger = match key.trigger {
        Trigger::Key(c) | Trigger::Function(c) => c,
    };
    u32::from(trigger)
        | (u32::from(key.control) << 8)
        | (u32::from(key.alt) << 9)
        | (u32::from(key.shift) << 10)
        | (u32::from(key.super_key) << 11)
}

const ACTIONS: [&str; super::SLOT_COUNT] = [
    "replay",
    "session",
    "bookmark",
    "replay and bookmark",
    "screenshot",
    "second replay",
    "third replay",
    "fourth replay",
    "clip and copy",
    "Quick Clip Preview",
];
type KeyCodes = [u32; ACTIONS.len()];

#[derive(Default)]
struct Shortcuts {
    requested: Cell<KeyCodes>,
    unavailable: Cell<KeyCodes>,
}

impl Shortcuts {
    fn register(
        &self,
        keys: KeyCodes,
        initial: bool,
        mut apply: impl FnMut(&KeyCodes) -> i32,
    ) -> Result<()> {
        // An unavailable shortcut must never prevent stopping replay.
        if self.requested.get() == keys {
            return Ok(());
        }
        if initial {
            self.requested.set(keys);
        }
        let mut next = keys;
        let mut unavailable = KeyCodes::default();
        let mut conflicts = Vec::new();
        loop {
            // Carbon changes the entire set atomically. At launch retry
            // without conflicting keys. An edit must install every new key.
            let failed = apply(&next);
            if failed == 0 {
                break;
            }
            ensure!(
                (1..=ACTIONS.len() as i32).contains(&failed) && next[failed as usize - 1] != 0,
                "macOS could not register keyboard shortcuts"
            );
            let slot = failed as usize - 1;
            let action = ACTIONS[slot];
            if initial {
                conflicts.push(action);
            } else if self.unavailable.get()[slot] != next[slot] {
                anyhow::bail!("The {action} shortcut is unavailable. Try another combination");
            }
            unavailable[slot] = next[slot];
            next[slot] = 0;
        }
        self.requested.set(keys);
        self.unavailable.set(unavailable);
        ensure!(
            conflicts.is_empty(),
            "Unavailable shortcuts: {}",
            conflicts.join(", ")
        );
        Ok(())
    }
}

impl Tray {
    pub fn bind_saved(&self, settings: &clipp_protocol::Settings) -> Result<()> {
        self.install(settings, true)
    }

    pub fn bind(&self, settings: &clipp_protocol::Settings) -> Result<()> {
        self.install(settings, false)
    }

    fn install(&self, settings: &clipp_protocol::Settings, initial: bool) -> Result<()> {
        let keys = bindings(settings)?.map(|key| key.map_or(0, shortcut));
        if self.events.is_some() {
            self.shortcuts.register(keys, initial, |next| unsafe {
                clipp_menu_keys(next.as_ptr())
            })?;
        }
        Ok(())
    }

    pub fn set_capture_state(&self, active: bool, recording: bool) {
        if self.events.is_some() && self.state.replace((active, recording)) != (active, recording) {
            unsafe { clipp_menu_state(active, recording) };
        }
    }

    pub fn notify(&self, message: &str) {
        if self.events.is_some()
            && let Ok(text) = CString::new(message)
        {
            unsafe { clipp_menu_notice(text.as_ptr()) };
        }
    }

    pub fn close(self) {
        if let Ok(dir) = clipp_protocol::runtime_dir()
            && let Ok(socket) = UnixDatagram::unbound()
        {
            let _ = socket.set_nonblocking(true);
            let _ = socket.send_to(b"quit", dir.join("dashboard.sock"));
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if self.events.is_some() {
            unsafe { clipp_menu_close() };
        }
    }
}

pub(crate) fn recording_sound() {
    if clipp_protocol::scope().is_ok_and(|s| s == "app") {
        unsafe { clipp_menu_sound() };
    }
}

pub(crate) fn talk_events(key: u16) -> u32 {
    static LIVE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*LIVE.get_or_init(|| clipp_protocol::scope().is_ok_and(|s| s == "app")) {
        return 0;
    }
    // SAFETY: reads only the selected input state and its Quartz event count.
    unsafe { clipp_talk_events(key) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_conflicts_preserve_other_shortcuts_and_do_not_block_replay_changes() {
        let shortcuts = Shortcuts::default();
        let keys = [8, 9, 10, 0, 7, 0, 0, 0, 0, 14];
        let active = Cell::new(KeyCodes::default());
        let register = |next: &KeyCodes| {
            if let Some(slot) = next.iter().position(|key| matches!(*key, 8 | 10 | 11)) {
                return slot as i32 + 1;
            }
            active.set(*next);
            0
        };
        let notice = shortcuts.register(keys, true, register).unwrap_err();
        assert!(notice.to_string().contains("replay, bookmark"));
        assert_eq!(active.get(), [0, 9, 0, 0, 7, 0, 0, 0, 0, 14]);
        shortcuts.register(keys, false, |_| unreachable!()).unwrap();

        let mut edited = keys;
        edited[0] = 11;
        assert!(shortcuts.register(edited, false, register).is_err());
        assert_eq!(active.get(), [0, 9, 0, 0, 7, 0, 0, 0, 0, 14]);
        edited[0] = 13;
        shortcuts.register(edited, false, register).unwrap();
        assert_eq!(active.get(), [13, 9, 0, 0, 7, 0, 0, 0, 0, 14]);
    }

    #[test]
    fn missing_native_handler_does_not_block_unrelated_settings() {
        let shortcuts = Shortcuts::default();
        let keys = [8, 9, 10, 0, 7, 0, 0, 0, 0, 0];
        assert!(shortcuts.register(keys, true, |_| -1).is_err());
        shortcuts.register(keys, false, |_| unreachable!()).unwrap();
    }

    #[test]
    fn modifier_and_function_keys_are_distinct() {
        let encoded = |s| shortcut(crate::tray::chord(s).unwrap().unwrap());
        assert_eq!(encoded("Ctrl+Option+Shift+Cmd+F20"), 0xf14);
        assert_eq!(encoded("Cmd+5"), 0x835);
        assert_eq!(encoded("Super+Alt+A"), encoded("Command+Option+a"));
        assert!(crate::tray::chord("F21").is_err());
        assert_eq!(talk_events(0), 0);
        assert_eq!(talk_events(12345), 0);
    }
}
