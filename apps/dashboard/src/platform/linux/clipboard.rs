use crate::platform::clipboard::Content;
use arboard::{Clipboard, SetExtLinux};

// A render can finish minutes after the request. Without a change counter,
// offer the file for explicit copy once it is ready.
pub(crate) fn sequence() -> Option<u32> {
    None
}

pub(in crate::platform) fn write(content: Content<'_>) -> bool {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let sent = match content {
            Content::File(path) => gst::glib::filename_to_uri(path, None)
                .is_ok_and(|uri| send("text/uri-list", &format!("{uri}\r\n"))),
            Content::Text(text) => send("text/plain;charset=utf-8", text),
        };
        if sent {
            return true;
        }
    }

    let Ok(mut clipboard) = Clipboard::new() else {
        return false;
    };
    if !content.set(clipboard.set().exclude_from_history()) {
        return false;
    }
    // X11 requests selection contents from the owning client on paste.
    thread_local! {
        static OWNER: std::cell::RefCell<Option<Clipboard>> = const { std::cell::RefCell::new(None) };
    }
    OWNER.with(|owner| owner.replace(Some(clipboard)));
    true
}

fn send(mime: &str, data: &str) -> bool {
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
