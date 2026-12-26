mod appearance;
pub(crate) mod microphone;
pub(crate) mod player;

use anyhow::{Result, ensure};
pub(crate) use appearance::configure;
use clipp_protocol::VideoFormat;
use std::{
    ffi::{CString, OsStr, c_char},
    fmt::Write,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

pub(crate) const ENCODERS: [&str; 3] = ["auto", "videotoolbox", "software"];
#[cfg(target_arch = "aarch64")]
pub(crate) const FORMATS: [VideoFormat; 5] = [
    VideoFormat::H264,
    VideoFormat::Hevc,
    VideoFormat::Av1,
    VideoFormat::HevcHdr,
    VideoFormat::Av1Hdr,
];
#[cfg(target_arch = "x86_64")]
pub(crate) const FORMATS: [VideoFormat; 3] =
    [VideoFormat::H264, VideoFormat::Hevc, VideoFormat::Av1];

unsafe extern "C" {
    fn clipp_clipboard_sequence() -> u32;
    fn clipp_reduced_motion() -> bool;
    fn clipp_bundle_executable(path: *const c_char, buffer: *mut u8, capacity: usize) -> usize;
    fn clipp_macos_version(version: *mut i32);
}

pub(crate) fn clipboard_sequence() -> u32 {
    unsafe { clipp_clipboard_sequence() }
}

pub(crate) fn reduced_motion() -> bool {
    unsafe { clipp_reduced_motion() }
}

pub(crate) fn append_to(report: &mut String) {
    let mut version = [0; 3];
    unsafe { clipp_macos_version(version.as_mut_ptr()) };
    let [major, minor, patch] = version;
    let arch = std::env::consts::ARCH;
    let _ = writeln!(report, "macOS {major}.{minor}.{patch} · {arch}");
}

// The native picker treats .app packages as a single file. Match the same
// executable as the running process, not a guessed path based on its name.
pub(crate) fn executable(path: PathBuf) -> Result<PathBuf> {
    let path = path.canonicalize()?;
    if path.is_file() {
        return Ok(path);
    }
    ensure!(
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app")),
        "Choose a macOS application"
    );
    let bundle = CString::new(path.as_os_str().as_bytes())?;
    let mut bytes = [0; 4096];
    let length =
        unsafe { clipp_bundle_executable(bundle.as_ptr(), bytes.as_mut_ptr(), bytes.len()) };
    ensure!(length > 0, "Application executable not found");
    let file = Path::new(OsStr::from_bytes(&bytes[..length])).canonicalize()?;
    ensure!(
        file.starts_with(&path) && file.is_file(),
        "Invalid application executable"
    );
    Ok(file)
}

#[test]
fn resolves_the_declared_executable_in_a_renamed_bundle() -> Result<()> {
    use std::{fs, os::unix::fs::PermissionsExt};
    let dir = tempfile::tempdir()?;
    let app = dir.path().join("Renamed Game.app");
    let binary = app.join("Contents/MacOS/actual-game");
    fs::create_dir_all(binary.parent().unwrap())?;
    fs::write(&binary, [])?;
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))?;
    fs::write(
        app.join("Contents/Info.plist"),
        r#"<?xml version="1.0"?>
        <plist version="1.0"><dict>
        <key>CFBundleExecutable</key><string>actual-game</string>
        <key>CFBundlePackageType</key><string>APPL</string>
        </dict></plist>"#,
    )?;
    assert_eq!(executable(app)?, binary.canonicalize()?);
    assert_eq!(executable(binary.clone())?, binary.canonicalize()?);
    assert!(executable(dir.path().to_owned()).is_err());
    Ok(())
}
