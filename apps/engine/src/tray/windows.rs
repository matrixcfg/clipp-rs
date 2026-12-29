use super::{Chord, Keys, SLOT_COUNT, Trigger, bindings};
mod commands;
mod menu;

use crate::runtime::Event;
use anyhow::{Result, bail};
use commands::{BindingChange, Command, Commands};
use std::{
    cell::Cell,
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex,
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    System::{
        LibraryLoader::GetModuleHandleW,
        Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject},
    },
    UI::{HiDpi::*, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
};

const TRAY: u32 = WM_APP + 10;
const SHOW_MENU: u32 = WM_APP + 14;
const RESTORE_ICON: u32 = WM_APP + 15;
const NIN_KEYSELECT: u32 = NIN_SELECT + 1;
thread_local! {
    static MENU_PENDING: Cell<bool> = const { Cell::new(false) };
}

unsafe extern "system" fn tray_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if message == TRAY {
            match lparam as u32 & 0xffff {
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    // A single click can deliver both events, including during TrackPopupMenu.
                    if !MENU_PENDING.replace(true) && PostMessageW(hwnd, SHOW_MENU, 0, 0) == 0 {
                        MENU_PENDING.set(false);
                    }
                }
                NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONUP => {
                    PostMessageW(hwnd, WM_COMMAND, 1, 0);
                }
                _ => {}
            }
            return 0;
        }
        if message >= 0xc000 && message == GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32 {
            PostMessageW(hwnd, RESTORE_ICON, 0, 0);
            return 0;
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn native(chord: Chord) -> (u32, u32) {
    let mut mods = MOD_NOREPEAT;
    for (enabled, mask) in [
        (chord.control, MOD_CONTROL),
        (chord.alt, MOD_ALT),
        (chord.shift, MOD_SHIFT),
        (chord.super_key, MOD_WIN),
    ] {
        if enabled {
            mods |= mask;
        }
    }
    let key = match chord.trigger {
        Trigger::Key(key) => u32::from(key),
        Trigger::Function(n) => 0x6f + u32::from(n),
    };
    (mods, key)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Hotkeys {
    keys: Keys,
    generations: [u16; SLOT_COUNT],
    revision: u64,
    changes_since_drain: u16,
}

impl Hotkeys {
    fn new(keys: Keys) -> Self {
        Self {
            keys,
            generations: [0; SLOT_COUNT],
            revision: 0,
            changes_since_drain: 0,
        }
    }

    fn id(&self, slot: usize) -> i32 {
        (usize::from(self.generations[slot]) * self.keys.len() + slot + 1) as i32
    }

    fn edit(&self, keys: Keys) -> Option<(Self, Self)> {
        // Each action has its own sequence of IDs. Reserve two steps for
        // changed slots so neither the attempt nor its rollback can reuse
        // an ID while a message for that registration might still be queued.
        let blocks = (0xbfff / self.keys.len()) as u16;
        if self.changes_since_drain + 2 >= blocks {
            return None;
        }
        let advance = |n, next| Self {
            keys: next,
            generations: std::array::from_fn(|i| {
                let generation = self.generations[i];
                if keys[i] == self.keys[i] {
                    generation
                } else {
                    (generation + n) % blocks
                }
            }),
            revision: self.revision + u64::from(n),
            changes_since_drain: self.changes_since_drain + n,
        };
        Some((advance(1, keys), advance(2, self.keys)))
    }

    fn queue_drained(&mut self) {
        self.changes_since_drain = 0;
    }

    fn install(
        &mut self,
        mut next: Self,
        replace: impl FnOnce(Self, Self) -> Result<()>,
    ) -> Result<()> {
        let result = replace(*self, next);
        if result.is_err() {
            // Partial registrations were removed. The unchanged ones are still live.
            for (key, old) in next.keys.iter_mut().zip(self.keys) {
                if *key != old {
                    *key = None;
                }
            }
        }
        *self = next;
        result
    }
}

fn recorder_event(action: u32) -> Option<Event> {
    Some(match action {
        1 => return open_dashboard().err().map(|e| Event::Notice(e.to_string())),
        2 => Event::Save,
        3 => Event::Toggle,
        4 => Event::Quit,
        5 => Event::Bookmark,
        6 => Event::SaveAndBookmark,
        7 => Event::Screenshot,
        8..=10 => Event::AlternateReplay((action - 8) as usize),
        11 => Event::SaveAndCopy,
        _ => return None,
    })
}

fn hotkey_event(
    active: &Hotkeys,
    edit: Option<&BindingChange>,
    id: WPARAM,
    chord: LPARAM,
) -> Option<Event> {
    let slot = id.checked_sub(1)? % active.keys.len();
    let (mods, key) = native(active.keys[slot]?);
    // MOD_NOREPEAT controls registration, not the physical chord in WM_HOTKEY.
    let received = chord as u32 | MOD_NOREPEAT;
    if id != active.id(slot) as usize || received != (key << 16) | mods {
        return None;
    }
    let event = recorder_event([2, 3, 5, 6, 7, 8, 9, 10, 11][slot])?;
    match edit {
        Some(edit) => edit.hotkey(active, slot, event),
        None => Some(event),
    }
}

fn replace(hwnd: HWND, old: Hotkeys, new: Hotkeys) -> Result<()> {
    replace_with(
        old,
        new,
        |id| unsafe {
            UnregisterHotKey(hwnd, id);
        },
        |id, binding| {
            let (mods, key) = native(binding);
            unsafe { RegisterHotKey(hwnd, id, mods, key) != 0 }
        },
    )
}

fn replace_with(
    old: Hotkeys,
    new: Hotkeys,
    mut unregister: impl FnMut(i32),
    mut register: impl FnMut(i32, Chord) -> bool,
) -> Result<()> {
    let mut clear_changed = |set: Hotkeys, end: usize| {
        for i in 0..end {
            if old.keys[i] != new.keys[i] && set.keys[i].is_some() {
                unregister(set.id(i));
            }
        }
    };
    // Free all moved chords before registering any of them, including swaps.
    clear_changed(old, old.keys.len());
    for (i, key) in new.keys.into_iter().enumerate() {
        if key != old.keys[i]
            && let Some(binding) = key
            && !register(new.id(i), binding)
        {
            clear_changed(new, i);
            let action = [
                "replay",
                "session",
                "bookmark",
                "shared replay and bookmark",
                "screenshot",
                "second replay",
                "third replay",
                "fourth replay",
                "clip and copy",
            ][i];
            bail!("The {action} shortcut is already in use")
        }
    }
    Ok(())
}

// A busy shortcut at startup should not disable unrelated keys. Settings edits
// still use a single transaction and roll back on any conflict.
fn bind_startup(keys: Keys, mut apply: impl FnMut(Keys) -> Result<()>) -> Result<()> {
    let Err(error) = apply(keys) else {
        return Ok(());
    };
    let mut available = Keys::default();
    for (i, key) in keys.into_iter().enumerate() {
        if key.is_some() {
            available[i] = key;
            if apply(available).is_err() {
                available[i] = None;
            }
        }
    }
    Err(error)
}

pub struct Tray {
    pub(crate) windows: crate::capture::WindowOffers,
    menu_state: Arc<Mutex<menu::State>>,
    hwnd: isize,
    thread: std::thread::JoinHandle<()>,
    commands: Arc<Commands>,
    wake: Arc<OwnedHandle>,
}
impl Tray {
    pub fn set_capture_state(&self, active: bool, recording: bool) {
        *self.menu_state.lock().unwrap() = menu::State { active, recording };
    }
    fn signal(&self) -> bool {
        unsafe { SetEvent(self.wake.as_raw_handle()) != 0 }
    }
    fn signal_or_post(&self) -> bool {
        self.signal() || unsafe { PostMessageW(self.hwnd as HWND, WM_NULL, 0, 0) != 0 }
    }
    pub fn bind(&self, settings: &clipp_protocol::Settings) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(3);
        bind_startup(bindings(settings)?, |keys| {
            if let Some(edit) = self.edit_keys(keys, deadline)? {
                edit.commit();
            }
            Ok(())
        })
    }
    pub fn edit(&self, settings: &clipp_protocol::Settings) -> Result<Option<BindingChange>> {
        self.edit_keys(bindings(settings)?, Instant::now() + Duration::from_secs(3))
    }
    fn edit_keys(&self, keys: Keys, deadline: Instant) -> Result<Option<BindingChange>> {
        self.commands
            .bind(keys, deadline, || self.signal())?
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))?
            .map_err(anyhow::Error::msg)
    }
    pub fn restore(&self, rollback: Option<BindingChange>) -> Result<()> {
        self.commands.restore(rollback, || self.signal_or_post())
    }
    pub fn notify(&self, s: &str) {
        self.commands.notify(s, || self.signal());
    }
    pub fn close(self) {
        self.commands.stop(
            || self.signal_or_post(),
            || unsafe {
                SendNotifyMessageW(self.hwnd as HWND, WM_CANCELMODE, 0, 0);
            },
            || unsafe { WaitForSingleObject(self.thread.as_raw_handle(), 100) != WAIT_OBJECT_0 },
        );
        let _ = self.thread.join();
    }
}
fn close_dashboard() {
    unsafe extern "system" fn close(hwnd: HWND, marker: LPARAM) -> i32 {
        if !unsafe { GetPropW(hwnd, marker as *const u16) }.is_null() {
            unsafe {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
        1
    }
    if let Ok(scope) = clipp_protocol::scope() {
        let marker = wide(&format!("ClippRS.Dashboard.{scope}"));
        unsafe {
            EnumWindows(Some(close), marker.as_ptr() as LPARAM);
        }
    }
}
fn open_dashboard() -> Result<()> {
    let exe = std::env::current_exe()?.with_file_name("clipp-dashboard.exe");
    std::process::Command::new(exe)
        .creation_flags(0x08000000)
        .spawn()?;
    Ok(())
}
pub fn spawn(events: SyncSender<Event>) -> Result<Tray> {
    let windows = crate::capture::WindowOffers::new();
    let observed = windows.clone();
    let menu_state = Arc::new(Mutex::new(menu::State::default()));
    let current = menu_state.clone();
    let (ready, rx) = mpsc::sync_channel(1);
    let event = unsafe { CreateEventW(null(), 0, 0, null()) };
    if event.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    let wake = Arc::new(unsafe { OwnedHandle::from_raw_handle(event) });
    let signal = wake.clone();
    let commands = Arc::new(Commands::new());
    let pending = commands.clone();
    let thread = std::thread::Builder::new()
        .name("tray".into())
        .spawn(move || unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let name = wide(&format!(
                "ClippRS.Tray.{}",
                clipp_protocol::scope().unwrap_or_default()
            ));
            let inst = GetModuleHandleW(null());
            let class = WNDCLASSW {
                lpfnWndProc: Some(tray_window_proc),
                hInstance: inst,
                lpszClassName: name.as_ptr(),
                ..Default::default()
            };
            RegisterClassW(&class);
            let hwnd = CreateWindowExW(
                0,
                name.as_ptr(),
                windows_sys::w!("clipp-rs Engine"),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                inst,
                null(),
            );
            if hwnd.is_null() {
                let _ = ready.send(Err(std::io::Error::last_os_error().to_string()));
                return;
            }
            let explorer = RegisterWindowMessageW(windows_sys::w!("TaskbarCreated"));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, explorer as isize);
            let mut data = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                uFlags: NIF_ICON | NIF_TIP | NIF_MESSAGE | NIF_SHOWTIP,
                uCallbackMessage: TRAY,
                ..Default::default()
            };
            data.hIcon = LoadIconW(inst, 101usize as *const u16);
            let tip = wide("clipp-rs • Local recorder");
            data.szTip[..tip.len()].copy_from_slice(&tip);
            let title = wide("clipp-rs");
            data.szInfoTitle[..title.len()].copy_from_slice(&title);
            if Shell_NotifyIconW(NIM_ADD, &data) == 0 {
                let _ = ready.send(Err("Windows could not create the notification icon".into()));
                return;
            }
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &data);
            let _watch = observed.watch_on_message_thread(hwnd);
            let _ = ready.send(Ok(hwnd as isize));
            let mut active = Hotkeys::new(Keys::default());
            let mut change = None;
            let mut msg = MSG::default();
            loop {
                match pending.next() {
                    Some(Command::Stop) => {
                        close_dashboard();
                        break;
                    }
                    Some(Command::Bind(edit)) => {
                        match edit.apply(&mut active, |old, new| replace(hwnd, old, new)) {
                            Ok(bound) => change = bound,
                            Err(error) => {
                                let _ = events.try_send(Event::Notice(error));
                            }
                        }
                    }
                    Some(Command::Restore(rollback)) => {
                        if let Err(error) =
                            rollback.apply(&mut active, |old, new| replace(hwnd, old, new))
                        {
                            let _ = events.try_send(Event::Notice(format!(
                                "Shortcut error: {error}; previous shortcuts could not be restored"
                            )));
                        }
                    }
                    Some(Command::Notice(s)) => {
                        data.uFlags = NIF_INFO;
                        // Saved recordings have their own opt-in sound when the export completes.
                        data.dwInfoFlags = if s.starts_with("Saved ") && s.ends_with(".mp4") {
                            NIIF_NOSOUND
                        } else {
                            0
                        };
                        data.szInfo.fill(0);
                        for (dst, src) in data.szInfo.iter_mut().take(254).zip(s.encode_utf16()) {
                            *dst = src;
                        }
                        Shell_NotifyIconW(NIM_MODIFY, &data);
                        data.uFlags = NIF_ICON | NIF_TIP | NIF_MESSAGE | NIF_SHOWTIP;
                    }
                    None => match MsgWaitForMultipleObjectsEx(
                        1,
                        &signal.as_raw_handle(),
                        INFINITE,
                        QS_ALLINPUT,
                        MWMO_INPUTAVAILABLE,
                    ) {
                        WAIT_FAILED => break,
                        WAIT_OBJECT_0 => continue,
                        _ => {}
                    },
                }
                // Keep hotkeys and window lifetime callbacks moving during bursts of commands.
                if PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) == 0 {
                    active.queue_drained();
                    continue;
                }
                let event = match msg.message {
                    WM_QUIT => break,
                    WM_HOTKEY => hotkey_event(&active, change.as_ref(), msg.wParam, msg.lParam),
                    WM_COMMAND => recorder_event(msg.wParam as u32 & 0xffff),
                    SHOW_MENU => {
                        let state = *current.lock().unwrap();
                        let action = menu::show(hwnd, state);
                        MENU_PENDING.set(false);
                        recorder_event(action)
                    }
                    RESTORE_ICON => {
                        Shell_NotifyIconW(NIM_ADD, &data);
                        Shell_NotifyIconW(NIM_SETVERSION, &data);
                        continue;
                    }
                    _ => {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                        continue;
                    }
                };
                if let Some(event) = event {
                    let _ = events.try_send(event);
                }
            }
            pending.disconnect();
            Shell_NotifyIconW(NIM_DELETE, &data);
            DestroyWindow(hwnd);
        })?;
    let hwnd = rx.recv()?.map_err(anyhow::Error::msg)?;
    Ok(Tray {
        windows,
        menu_state,
        hwnd,
        thread,
        commands,
        wake,
    })
}

#[test]
fn function_key_maps_to_win32_registration() {
    let active = Hotkeys::new(super::validate("F7", "Ctrl+Alt+F8", "", "").unwrap());
    let mods = MOD_CONTROL | MOD_ALT;
    assert_eq!(native(active.keys[1].unwrap()), (mods | MOD_NOREPEAT, 119));
    let chord = (119 << 16) | mods as LPARAM;
    let press = |id, chord| hotkey_event(&active, None, id, chord);
    assert!(matches!(press(2, chord), Some(Event::Toggle)));
    assert!(matches!(
        press(2, chord | MOD_NOREPEAT as LPARAM),
        Some(Event::Toggle)
    ));
    assert!(press(2, chord ^ MOD_ALT as LPARAM).is_none());
    for id in [0, 1, 3, 7, usize::MAX] {
        assert!(press(id, chord).is_none());
    }
}

pub(crate) fn recording_sound() {
    unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::MessageBeep(
            windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONASTERISK,
        );
    }
}
