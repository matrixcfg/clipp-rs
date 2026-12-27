pub(super) mod clipboard;
pub(crate) mod diagnostics;
pub(crate) mod microphone;
pub(crate) mod player;

use clipp_protocol::VideoFormat;
use slint::ComponentHandle;

pub(crate) const REQUIRE_WINDOW_SELECTION: bool = false;
pub(crate) const ENCODERS: [&str; 4] = ["auto", "software", "nvenc", "vaapi"];
pub(crate) const FORMATS: [VideoFormat; 3] =
    [VideoFormat::H264, VideoFormat::Hevc, VideoFormat::Av1];

pub(crate) fn reduced_motion() -> bool {
    false
}

pub(crate) fn uses_package_installer(status: &clipp_protocol::UpdateStatus) -> bool {
    status.install_dir.as_ref() == Some(&clipp_protocol::installation::Package::Debian.location())
}

pub(crate) fn configure(ui: &crate::Dashboard) {
    let store = ui.global::<crate::Store>();
    let system = std::env::var_os("CLIPP_SYSTEM_TITLEBAR").is_some_and(|v| v == "1");
    ui.set_integrated_frame(!system);
    store.set_system_titlebar(system);
    store.set_has_quit_action(true);
    store.set_decoder_name("GStreamer".into());
    store.set_manual_update_help("For source builds, update from the repository. Packaged releases are available in Release notes.".into());
}
