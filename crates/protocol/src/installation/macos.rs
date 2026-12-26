use anyhow::{Context, Result, ensure};
use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

fn bundle(exe: &Path) -> Option<&Path> {
    let dir = exe.parent()?;
    let root = dir.parent()?.parent()?;
    (dir.ends_with("Contents/MacOS") && root.extension()? == "app").then_some(root)
}

pub fn installed_directory() -> Result<PathBuf> {
    let exe = env::current_exe()?.canonicalize()?;
    let root = bundle(&exe).context("Updates require a packaged macOS application")?;
    ensure!(
        root.join("Contents/Info.plist").is_file()
            && root.join("Contents/MacOS/clipp-dashboard").is_file()
            && root.join("Contents/MacOS/clipp-engine").is_file(),
        "Incomplete clipp-rs application"
    );
    Ok(root.to_owned())
}

pub fn installation_in_progress() -> bool {
    false
}

pub fn engine_command() -> Result<Command> {
    Ok(Command::new(
        env::current_exe()?.with_file_name("clipp-engine"),
    ))
}

pub fn dashboard_command() -> Result<Command> {
    Ok(Command::new(
        env::current_exe()?.with_file_name("clipp-dashboard"),
    ))
}

pub(crate) fn media_dir(exe: &Path) -> Result<PathBuf> {
    // Packaged builds must use their own tools, even if a development
    // checkout or a different ffmpeg is available elsewhere on the Mac.
    let dir = if let Some(root) = bundle(exe) {
        root.join("Contents/MacOS")
    } else {
        exe.ancestors()
            .find(|p| p.file_name().is_some_and(|s| s == "target"))
            .context("Missing macOS app bundle or Cargo target directory")?
            .join("media")
    };
    ensure!(
        ["ffmpeg", "ffprobe"]
            .iter()
            .all(|tool| dir.join(tool).is_file()),
        "Missing FFmpeg or ffprobe in {}",
        dir.display()
    );
    Ok(dir)
}

#[test]
fn application_location_is_independent_of_the_bundle_name() {
    let app = Path::new("/Users/test/Applications/My Clips.app");
    assert_eq!(bundle(&app.join("Contents/MacOS/clipp-engine")), Some(app));
    assert!(bundle(Path::new("/tmp/target/debug/clipp-engine")).is_none());
    assert!(bundle(&app.join("Contents/Resources/clipp-engine")).is_none());
}
