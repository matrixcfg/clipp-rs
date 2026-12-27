use crate::platform::clipboard::Content;
use arboard::{Clipboard, SetExtWindows};
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;

pub(crate) fn sequence() -> Option<u32> {
    Some(unsafe { GetClipboardSequenceNumber() })
}

pub(in crate::platform) fn write(content: Content<'_>) -> bool {
    Clipboard::new().is_ok_and(|mut clipboard| {
        content.set(clipboard.set().exclude_from_history().exclude_from_cloud())
    })
}
