use arboard::Clipboard;
#[cfg(target_os = "linux")]
use arboard::SetExtLinux;
#[cfg(windows)]
use arboard::SetExtWindows;
use std::path::Path;

pub fn sequence() -> Option<u32> {
    #[cfg(windows)]
    {
        Some(unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() })
    }
    #[cfg(target_os = "linux")]
    None
}

pub(super) fn write(operation: impl FnOnce(&mut Clipboard) -> Result<(), arboard::Error>) -> bool {
    let Ok(mut clipboard) = Clipboard::new() else {
        return false;
    };
    if operation(&mut clipboard).is_err() {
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

pub fn file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(target_os = "linux")]
    if wayland()
        && let Ok(uri) = gst::glib::filename_to_uri(path, None)
        && send("text/uri-list", &format!("{uri}\r\n"))
    {
        return true;
    }
    write(|clipboard| {
        let data = clipboard.set().exclude_from_history();
        #[cfg(windows)]
        let data = data.exclude_from_cloud();
        data.file_list(&[path])
    })
}

#[cfg(target_os = "linux")]
pub(super) fn wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

#[cfg(target_os = "linux")]
pub(super) fn send(mime: &str, data: &str) -> bool {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let Ok(mut child) = Command::new("wl-copy")
        .args(["--type", mime])
        .stdin(Stdio::piped())
        .spawn()
    else {
        return false;
    };
    let sent = child
        .stdin
        .take()
        .is_some_and(|mut pipe| pipe.write_all(data.as_bytes()).is_ok());
    child.wait().is_ok_and(|s| s.success()) && sent
}
