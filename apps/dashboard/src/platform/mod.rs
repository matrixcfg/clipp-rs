pub(crate) mod client;
pub(crate) mod clipboard;
pub(crate) mod filmstrip;
mod playback_view;
use playback_view::PlaybackView;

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
pub(crate) use unix::{dialogs, frame, installation, preview};
#[cfg(windows)]
pub(crate) use windows::{ComApartment, dialogs, frame, installation, preview};

#[cfg(target_os = "linux")]
pub(crate) use linux::{drag, uses_package_installer};
#[cfg(target_os = "macos")]
pub(crate) use macos::start_at_login;
#[cfg(not(target_os = "linux"))]
pub(crate) fn uses_package_installer(_: &clipp_protocol::UpdateStatus) -> bool {
    false
}

#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/appearance.rs"]
mod macos_appearance;

fn export_filter(ext: &str) -> anyhow::Result<(&'static str, &'static str)> {
    Ok(match ext {
        "png" => ("Export screenshot", "PNG image"),
        "mp4" => ("Export clip", "MP4 video"),
        "wav" => ("Export audio", "WAV audio"),
        "flac" => ("Export audio", "FLAC audio"),
        "m4a" => ("Export audio", "M4A audio (AAC)"),
        _ => anyhow::bail!("Unsupported export format"),
    })
}

#[derive(Clone, Copy)]
pub(crate) struct PreviewPosition {
    pub progress: f32,
    pub muted: bool,
}
