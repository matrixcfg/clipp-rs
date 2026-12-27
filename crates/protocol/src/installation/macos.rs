use anyhow::{Context, Result, ensure};
use std::{
    env,
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::Command,
};

fn bundle(exe: &Path) -> Option<&Path> {
    let dir = exe.parent()?;
    let root = dir.parent()?.parent()?;
    (dir.ends_with("Contents/MacOS") && root.extension()? == "app").then_some(root)
}

fn binaries(root: &Path) -> Result<PathBuf> {
    // Check components before resolving the outer path. A link inside an
    // otherwise valid bundle must never redirect a helper to another app.
    let contents = root.join("Contents");
    let bin = contents.join("MacOS");
    ensure!(
        root.symlink_metadata()?.is_dir()
            && contents.symlink_metadata()?.is_dir()
            && bin.symlink_metadata()?.is_dir()
            && contents.join("Info.plist").symlink_metadata()?.is_file(),
        "Invalid clipp-rs application layout"
    );
    for tool in ["clipp-dashboard", "clipp-engine", "ffmpeg", "ffprobe"] {
        let meta = bin.join(tool).symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.mode() & 0o111 != 0,
            "Invalid bundled {tool}"
        );
    }
    Ok(bin)
}

pub fn installed_directory() -> Result<PathBuf> {
    let exe = env::current_exe()?;
    let root = bundle(&exe).context("Updates require a packaged macOS application")?;
    binaries(root)?;
    Ok(root.canonicalize()?)
}

pub fn installation_in_progress() -> bool {
    false
}

pub fn engine_command() -> Result<Command> {
    Ok(recorder_command(&sibling("clipp-engine")?))
}

fn recorder_command(path: &Path) -> Command {
    // The dashboard can exit at any time. SMAppService can stop the whole
    // process group of the login launcher when startup is unregistered.
    let mut command = Command::new(path);
    command.process_group(0);
    command
}

pub fn dashboard_command() -> Result<Command> {
    Ok(Command::new(sibling("clipp-dashboard")?))
}

fn sibling(name: &str) -> Result<PathBuf> {
    let exe = env::current_exe()?;
    Ok(match bundle(&exe) {
        Some(root) => binaries(root)?.join(name),
        None => exe.with_file_name(name),
    })
}

pub(crate) fn media_dir(exe: &Path) -> Result<PathBuf> {
    // Packaged builds must use their own tools, even if a development
    // checkout or a different ffmpeg is available elsewhere on the Mac.
    if let Some(root) = bundle(exe) {
        return binaries(root);
    }
    let dir = exe
        .ancestors()
        .find(|p| p.file_name().is_some_and(|s| s == "target"))
        .context("Missing macOS app bundle or Cargo target directory")?
        .join("media");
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
fn recorder_starts_in_its_own_process_group() -> Result<()> {
    use rustix::process::{Pid, getpgid};
    use std::process::Stdio;

    // Keep a harmless child alive until the group check, then close its input.
    let mut child = recorder_command(Path::new("/bin/cat"))
        .stdin(Stdio::piped())
        .spawn()?;
    let pid = Pid::from_child(&child);
    let group = getpgid(Some(pid));
    assert!(child.wait()?.success());
    assert_eq!(group?, pid);
    Ok(())
}

#[test]
fn application_location_is_independent_of_the_bundle_name() {
    let app = Path::new("/Users/test/Applications/My Clips.app");
    assert_eq!(bundle(&app.join("Contents/MacOS/clipp-engine")), Some(app));
    assert!(bundle(Path::new("/tmp/target/debug/clipp-engine")).is_none());
    assert!(bundle(&app.join("Contents/Resources/clipp-engine")).is_none());
}

#[test]
fn a_packaged_helper_cannot_redirect_to_an_external_executable() -> Result<()> {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    let dir = env::temp_dir().join(format!("clipp-bundle-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let app = dir.join("Renamed.app");
    let bin = app.join("Contents/MacOS");
    fs::create_dir_all(&bin)?;
    fs::write(app.join("Contents/Info.plist"), "")?;
    for tool in ["clipp-dashboard", "clipp-engine", "ffmpeg", "ffprobe"] {
        let path = bin.join(tool);
        fs::write(&path, "fixture")?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    let exe = bin.join("clipp-engine");
    assert_eq!(media_dir(&exe)?, bin);
    let ffmpeg = bin.join("ffmpeg");
    let outside = dir.join("outside");
    fs::rename(&ffmpeg, &outside)?;
    symlink(&outside, &ffmpeg)?;
    assert!(media_dir(&exe).is_err());
    fs::remove_file(&ffmpeg)?;
    fs::rename(&outside, &ffmpeg)?;
    fs::rename(&bin, &outside)?;
    symlink(outside, bin)?;
    assert!(media_dir(&exe).is_err());
    fs::remove_dir_all(dir)?;
    Ok(())
}
