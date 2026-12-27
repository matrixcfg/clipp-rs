use crate::platform::clipboard::Content;
use arboard::{Clipboard, SetExtApple};

unsafe extern "C" {
    fn clipp_clipboard_sequence() -> u32;
}

pub(crate) fn sequence() -> Option<u32> {
    Some(unsafe { clipp_clipboard_sequence() })
}

pub(in crate::platform) fn write(content: Content<'_>) -> bool {
    Clipboard::new().is_ok_and(|mut clipboard| content.set(clipboard.set().exclude_from_history()))
}
