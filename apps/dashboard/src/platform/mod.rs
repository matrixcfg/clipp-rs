pub(crate) mod client;
pub(crate) mod clipboard;
pub(crate) mod filmstrip;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::{dialogs, frame, preview};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::{ENCODERS, FORMATS, configure, microphone, player};
#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::{ENCODERS, FORMATS, configure, microphone, player};
#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/appearance.rs"]
mod macos_appearance;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{
    ComApartment, ENCODERS, FORMATS, configure, dialogs, frame, microphone, player, preview,
};

#[derive(Clone, Copy)]
pub(crate) struct PreviewPosition {
    pub progress: f32,
    pub muted: bool,
}
