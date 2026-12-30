#[path = "../../../clipboard.rs"]
mod shared;
#[cfg(target_os = "macos")]
use arboard::SetExtApple;
#[cfg(target_os = "linux")]
use arboard::SetExtLinux;
#[cfg(windows)]
use arboard::SetExtWindows;
pub use shared::sequence;

pub fn file(path: &std::path::Path) -> bool {
    shared::file(path, || true)
}

pub fn text(text: &str) -> bool {
    #[cfg(target_os = "linux")]
    if shared::wayland() && shared::send("text/plain;charset=utf-8", text, || true) {
        return true;
    }
    shared::write(|clipboard| {
        let data = clipboard.set().exclude_from_history();
        #[cfg(windows)]
        let data = data.exclude_from_cloud();
        data.text(text).is_ok()
    })
}
