use super::{Chord, Keys, Trigger, bindings};
mod commands;
mod menu;

use crate::runtime::Event;
use anyhow::{Result, bail};
use commands::{Command, Commands};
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
fn hotkey_action(keys: &Keys, id: WPARAM, chord: LPARAM) -> u32 {
    // A provisional registration can leave a message queued after rollback.
    let slot = id.wrapping_sub(1);
    let Some(Some(binding)) = keys.get(slot) else {
        return 0;
    };
    let (mods, key) = native(*binding);
    // MOD_NOREPEAT controls registration, not the physical chord in WM_HOTKEY.
    let received = chord as u32 | MOD_NOREPEAT;
    if received != (key << 16) | mods {
        return 0;
    }
    [2, 3, 5, 6, 7, 8][slot]
}
fn replace(hwnd: HWND, keys: Keys) -> Result<()> {
    for i in 1..=keys.len() as i32 {
        unsafe { UnregisterHotKey(hwnd, i) };
    }
    for (i, key) in keys.into_iter().enumerate() {
        if let Some((mods, k)) = key.map(native)
            && unsafe { RegisterHotKey(hwnd, i as i32 + 1, mods, k) } == 0
        {
            for j in 0..i {
                unsafe {
                    UnregisterHotKey(hwnd, j as i32 + 1);
                }
            }
            let action = [
                "replay",
                "session",
                "bookmark",
                "shared replay and bookmark",
                "screenshot",
                "alternate replay",
            ][i];
            bail!("The {action} shortcut is already in use")
        }
    }
    Ok(())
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
    pub fn bind(&self, settings: &clipp_protocol::Settings) -> Result<()> {
        let keys = bindings(settings)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        self.commands
            .bind(keys, deadline, || self.signal())?
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))?
            .map_err(anyhow::Error::msg)
    }
    pub fn notify(&self, s: &str) {
        self.commands.notify(s, || self.signal());
    }
    pub fn close(self) {
        self.commands.stop(
            || self.signal() || unsafe { PostMessageW(self.hwnd as HWND, WM_NULL, 0, 0) != 0 },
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
            let mut keys = Keys::default();
            let mut msg = MSG::default();
            loop {
                match pending.next() {
                    Some(Command::Stop) => {
                        close_dashboard();
                        break;
                    }
                    Some(Command::Bind(edit)) => {
                        if let Some(error) = edit.apply(&mut keys, |new| replace(hwnd, new)) {
                            let _ = events.try_send(Event::Notice(error));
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
                    continue;
                }
                let action = match msg.message {
                    WM_QUIT => break,
                    WM_HOTKEY => hotkey_action(&keys, msg.wParam, msg.lParam),
                    WM_COMMAND => msg.wParam as u32 & 0xffff,
                    SHOW_MENU => {
                        let state = *current.lock().unwrap();
                        let action = menu::show(hwnd, state);
                        MENU_PENDING.set(false);
                        action
                    }
                    RESTORE_ICON => {
                        Shell_NotifyIconW(NIM_ADD, &data);
                        Shell_NotifyIconW(NIM_SETVERSION, &data);
                        0
                    }
                    _ => {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                        0
                    }
                };
                let event = match action {
                    8 => Event::AlternateReplay,
                    1 => {
                        if let Err(e) = open_dashboard() {
                            let _ = events.try_send(Event::Notice(e.to_string()));
                        }
                        continue;
                    }
                    2 => Event::Save,
                    3 => Event::Toggle,
                    5 => Event::Bookmark,
                    6 => Event::SaveAndBookmark,
                    7 => Event::Screenshot,
                    4 => Event::Quit,
                    _ => continue,
                };
                let _ = events.try_send(event);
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
    let keys = super::validate("F7", "Ctrl+Alt+F8", "", "").unwrap();
    let mods = MOD_CONTROL | MOD_ALT;
    assert_eq!(native(keys[1].unwrap()), (mods | MOD_NOREPEAT, 119));
    let chord = (119 << 16) | mods as LPARAM;
    assert_eq!(hotkey_action(&keys, 2, chord), 3);
    assert_eq!(hotkey_action(&keys, 2, chord | MOD_NOREPEAT as LPARAM), 3);
    assert_eq!(hotkey_action(&keys, 2, chord ^ MOD_ALT as LPARAM), 0);
    for id in [0, 1, 3, 7, usize::MAX] {
        assert_eq!(hotkey_action(&keys, id, chord), 0);
    }
}

pub(crate) fn recording_sound() {
    unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::MessageBeep(
            windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONASTERISK,
        );
    }
}
