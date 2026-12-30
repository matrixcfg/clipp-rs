mod backdrop;
pub(super) mod clipboard;
pub(crate) mod diagnostics;
pub(crate) mod dialogs;
pub(crate) mod frame;
pub(crate) mod installation;
pub(crate) mod microphone;
pub(crate) mod player;
pub(crate) mod preview;
mod shortcuts;

use crate::Dashboard;
use anyhow::{Result, bail};
use clipp_protocol::VideoFormat;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::ComponentHandle;
use std::{ffi::OsStr, os::windows::ffi::OsStrExt};
use windows::Win32::{
    Foundation::HWND,
    System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
    UI::WindowsAndMessaging::{SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW},
};

pub(crate) const REQUIRE_WINDOW_SELECTION: bool = false;
pub(crate) const ENCODERS: [&str; 5] = ["auto", "software", "nvenc", "qsv", "amf"];
pub(crate) const FORMATS: [VideoFormat; 5] = [
    VideoFormat::H264,
    VideoFormat::Hevc,
    VideoFormat::Av1,
    VideoFormat::HevcHdr,
    VideoFormat::Av1Hdr,
];

pub(crate) fn configure(ui: &Dashboard) {
    let store = ui.global::<crate::Store>();
    store.set_has_push_to_talk(true);
    store.set_has_uninstaller(true);
    store.set_decoder_name("Windows".into());
    store.set_manual_update_help(
        "This portable copy updates manually. Download the next portable ZIP from Release notes."
            .into(),
    );
}

pub(crate) fn reduced_motion() -> bool {
    let mut animate = 1i32;
    // SPI_GETCLIENTAREAANIMATION writes a Win32 BOOL.
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(std::ptr::addr_of_mut!(animate).cast()),
            Default::default(),
        );
    }
    animate == 0
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}

fn hwnd(ui: &impl ComponentHandle) -> Result<HWND> {
    match ui.window().window_handle().window_handle()?.as_raw() {
        RawWindowHandle::Win32(handle) => Ok(HWND(handle.hwnd.get() as *mut _)),
        _ => bail!("clipp-rs requires a Windows window"),
    }
}

pub(crate) struct ComApartment;

impl ComApartment {
    pub fn init() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
        Ok(Self)
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}
