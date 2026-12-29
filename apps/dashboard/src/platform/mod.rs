pub(crate) mod client;
pub(crate) mod clipboard;
pub(crate) mod filmstrip;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::{
    ENCODERS, FORMATS, configure, dialogs, drag, frame, microphone, player, preview,
};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{
    ComApartment, ENCODERS, FORMATS, configure, dialogs, frame, microphone, player, preview,
};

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
