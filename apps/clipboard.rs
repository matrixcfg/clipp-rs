use arboard::Clipboard;
#[cfg(target_os = "macos")]
use arboard::SetExtApple;
#[cfg(target_os = "linux")]
use arboard::SetExtLinux;
#[cfg(windows)]
use arboard::SetExtWindows;
use std::path::Path;

pub fn sequence() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn clipp_clipboard_sequence() -> u32;
        }
        // SAFETY: the native helper only reads the general pasteboard change count.
        Some(unsafe { clipp_clipboard_sequence() })
    }
    #[cfg(windows)]
    {
        Some(unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() })
    }
    #[cfg(target_os = "linux")]
    None
}

pub(super) fn write(operation: impl FnOnce(&mut Clipboard) -> bool) -> bool {
    let Ok(mut clipboard) = Clipboard::new() else {
        return false;
    };
    if !operation(&mut clipboard) {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        // X11 requests selection contents from the owning client on paste.
        thread_local! {
            static OWNER: std::cell::RefCell<Option<Clipboard>> = const { std::cell::RefCell::new(None) };
        }
        OWNER.with(|owner| owner.replace(Some(clipboard)));
    }
    true
}

pub fn file(path: &Path, current: impl Fn() -> bool) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(target_os = "linux")]
    if wayland()
        && let Ok(uri) = gst::glib::filename_to_uri(path, None)
        && send("text/uri-list", &format!("{uri}\r\n"), &current)
    {
        return true;
    }
    write(|clipboard| {
        let data = clipboard.set().exclude_from_history();
        #[cfg(windows)]
        let data = data.exclude_from_cloud();
        // On Windows set() retries OpenClipboard and holds it through file_list.
        // Check for a newer clipboard owner only after those retries.
        current() && data.file_list(&[path]).is_ok()
    })
}

#[cfg(target_os = "linux")]
pub(super) fn wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

#[cfg(target_os = "linux")]
pub(super) fn send(mime: &str, data: &str, current: impl Fn() -> bool) -> bool {
    let mut command = std::process::Command::new("wl-copy");
    command.args(["--type", mime]);
    send_with(&mut command, data, current).unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn send_with(
    command: &mut std::process::Command,
    data: &str,
    current: impl Fn() -> bool,
) -> std::io::Result<bool> {
    use std::{
        io::Write,
        os::{fd::OwnedFd, unix::net::UnixStream},
        time::{Duration, Instant},
    };

    // Queue the small URI or diagnostic text privately before spawning. Even a
    // helper that never reads stdin must not block the library worker.
    let (input, mut output) = UnixStream::pair()?;
    output.set_nonblocking(true)?;
    output.write_all(data.as_bytes())?;
    drop(output);
    if !current() {
        return Ok(false);
    }
    let mut child = command.stdin(OwnedFd::from(input)).spawn()?;
    let deadline = Instant::now() + Duration::from_secs(1);
    while current() && Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.success()),
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    child.wait()?;
    Ok(false)
}
