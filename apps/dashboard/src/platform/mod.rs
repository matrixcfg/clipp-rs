pub(crate) mod client;
pub(crate) mod clipboard;
pub(crate) mod filmstrip;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as native;
#[cfg(target_os = "macos")]
use macos as native;
#[cfg(windows)]
use windows as native;

pub(crate) use native::{
    ENCODERS, FORMATS, REQUIRE_WINDOW_SELECTION, configure, diagnostics, microphone, player,
    reduced_motion,
};
#[cfg(unix)]
pub(crate) use unix::{dialogs, frame, preview};
#[cfg(windows)]
pub(crate) use windows::{ComApartment, dialogs, frame, preview};

#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/appearance.rs"]
mod macos_appearance;

#[derive(Clone, Copy)]
pub(crate) struct PreviewPosition {
    pub progress: f32,
    pub muted: bool,
}
