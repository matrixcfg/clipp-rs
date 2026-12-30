use super::installation;
use crate::capture::{FREE_SPACE_RESERVE, available_space};
use crate::updates::manifest;
use anyhow::{Context, Result, bail, ensure};
use semver::Version;
use sha2::{Digest, Sha256};
use std::{
    ffi::{CString, c_char},
    fs::{self, File},
    io::{self, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tempfile::{TempDir, TempPath};

const BUNDLE: &str = "clipp-rs.app";

unsafe extern "C" {
    fn clipp_verify_update_identity(installed: *const c_char, replacement: *const c_char) -> i32;
}

pub struct Prepared {
    installed: PathBuf,
    staging: TempDir,
    digest: [u8; 32],
    original: File,
    replacement: File,
}

pub async fn prepare(stage: TempDir, version: &Version, json: &[u8]) -> Result<Prepared> {
    let installed = installation::running()?.dir;
    let release = manifest::parse(json, version)?;
    // Keep the lock on the original download while the disk image driver
    // opens its own read-only snapshot. Recheck that exact copy first.
    let image = snapshot(stage.path())?;
    release.verify_setup(regular_file(&image)?, &manifest::public_key()?, || Ok(()))?;
    unpack(&image, version, installed)
}

fn snapshot(stage: &Path) -> Result<TempPath> {
    let source = regular_file(&stage.join(super::STAGED_FILE))?;
    let meta = source.metadata()?;
    ensure!(meta.len() <= manifest::SETUP_LIMIT, "Invalid disk image");
    require_space(stage, meta.len())?;
    let mut image = tempfile::Builder::new().suffix(".dmg").tempfile_in(stage)?;
    let bytes = io::copy(&mut source.take(meta.len() + 1), &mut image)?;
    ensure!(bytes == meta.len(), "The disk image changed during staging");
    image
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o400))?;
    Ok(image.into_temp_path())
}

fn regular_file(path: &Path) -> Result<File> {
    ensure!(path.symlink_metadata()?.is_file(), "Invalid update file");
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1,
        "Unexpected link or device in the update"
    );
    Ok(file)
}

fn require_space(dir: &Path, bytes: u64) -> Result<()> {
    ensure!(
        available_space(dir)?.saturating_sub(bytes) > FREE_SPACE_RESERVE,
        "The update needs more space to keep recording safely"
    );
    Ok(())
}

fn unpack(image: &Path, version: &Version, installed: PathBuf) -> Result<Prepared> {
    // The mounted volume is read-only. Make the replacement on the same
    // filesystem as the running application so the swap cannot tear.
    let parent = installed
        .parent()
        .context("Missing application directory")?;
    let staging = tempfile::Builder::new()
        .prefix(".clipp-update-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let mount = tempfile::tempdir()?;
    run(Command::new("/usr/bin/hdiutil")
        .args([
            "attach",
            "-readonly",
            "-nobrowse",
            "-noautoopen",
            "-mountpoint",
        ])
        .arg(mount.path())
        .arg(image))?;
    let mounted = mount.path().join(BUNDLE);
    let next = staging.path().join(BUNDLE);
    let copy = (|| -> Result<_> {
        let (digest, size) = bundle_digest(&mounted)?;
        require_space(parent, size)?;
        run(Command::new("/usr/bin/ditto").arg(&mounted).arg(&next))?;
        Ok(digest)
    })();
    run(Command::new("/usr/bin/hdiutil")
        .arg("detach")
        .arg(mount.path()))?;
    let digest = copy?;
    validate(&next, version)?;
    verify_identity(&installed, &next)?;
    Prepared::new(installed, staging, digest)
}

fn run(command: &mut Command) -> Result<()> {
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::null()).spawn()?;
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{:?} timed out", command.get_program());
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    ensure!(
        status.success(),
        "{:?} failed ({status})",
        command.get_program()
    );
    Ok(())
}

fn check_application(bin: &Path) -> Result<()> {
    for name in ["clipp-engine", "clipp-dashboard"] {
        run(Command::new(bin.join(name)).arg("--check-application"))
            .with_context(|| format!("Check {name} startup"))?;
    }
    Ok(())
}

fn verify_identity(installed: &Path, next: &Path) -> Result<()> {
    let installed = CString::new(installed.as_os_str().as_bytes())?;
    let next = CString::new(next.as_os_str().as_bytes())?;
    // SAFETY: Security.framework checks both paths synchronously.
    let status = unsafe { clipp_verify_update_identity(installed.as_ptr(), next.as_ptr()) };
    ensure!(
        status == 0,
        "Invalid or changed application signature (macOS {status})"
    );
    Ok(())
}

fn validate(app: &Path, version: &Version) -> Result<()> {
    let plist = app.join("Contents/Info.plist");
    for (field, expected) in [
        ("CFBundleIdentifier", "com.github.ohne-b.clipp-rs"),
        ("CFBundleExecutable", "clipp-dashboard"),
        ("ClippVersion", &version.to_string()),
    ] {
        let result = Command::new("/usr/bin/plutil")
            .args(["-extract", field, "raw", "-o", "-"])
            .arg(&plist)
            .output()?;
        ensure!(
            result.status.success() && std::str::from_utf8(&result.stdout)?.trim_end() == expected,
            "The update has the wrong {field}"
        );
    }

    // Distribution builds contain single-architecture 64-bit Mach-O files.
    // Avoid requiring Xcode command line tools on a user's machine.
    #[cfg(target_arch = "aarch64")]
    const CPU_TYPE: u32 = 0x0100000c;
    #[cfg(target_arch = "x86_64")]
    const CPU_TYPE: u32 = 0x01000007;
    for tool in ["clipp-engine", "clipp-dashboard", "ffmpeg", "ffprobe"] {
        let file = app.join("Contents/MacOS").join(tool);
        let mut header = [0; 8];
        let mut file = regular_file(&file)?;
        file.read_exact(&mut header)?;
        ensure!(
            header[..4] == 0xfeedfacfu32.to_le_bytes()
                && header[4..] == CPU_TYPE.to_le_bytes()
                && file.metadata()?.mode() & 0o111 != 0,
            "Invalid or incompatible {tool} in the Mac update"
        );
    }
    Ok(())
}

// An ad-hoc code signature alone does not bind the staged app to the
// Minisign-verified DMG. Compare all names, executable bits and contents
// against the mounted image again immediately before replacement.
fn bundle_digest(app: &Path) -> Result<([u8; 32], u64)> {
    fn hash(path: &Path, digest: &mut Sha256) -> Result<u64> {
        let mut size = 0u64;
        ensure!(path.symlink_metadata()?.is_dir(), "Invalid app directory");
        let mut entries = fs::read_dir(path)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        digest.update((entries.len() as u64).to_le_bytes());
        for entry in entries {
            let name = entry.file_name();
            digest.update((name.len() as u64).to_le_bytes());
            digest.update(name.as_bytes());
            let meta = entry.metadata()?;
            if meta.is_dir() {
                digest.update(b"d");
                size = size.saturating_add(hash(&entry.path(), digest)?);
            } else {
                let file = regular_file(&entry.path())?;
                let meta = file.metadata()?;
                digest.update(b"f");
                digest.update((meta.mode() & 0o111).to_le_bytes());
                digest.update(meta.len().to_le_bytes());
                size = size.saturating_add(meta.len());
                ensure!(
                    io::copy(&mut file.take(meta.len().saturating_add(1)), digest)? == meta.len(),
                    "Application changed while verifying"
                );
            }
        }
        Ok(size)
    }
    let mut digest = Sha256::new();
    let size = hash(app, &mut digest)?;
    Ok((digest.finalize().into(), size))
}

impl Prepared {
    fn new(installed: PathBuf, staging: TempDir, digest: [u8; 32]) -> Result<Self> {
        let directory = |path: &Path| {
            File::options()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(path)
        };
        Ok(Self {
            original: directory(&installed)?,
            replacement: directory(&staging.path().join(BUNDLE))?,
            installed,
            staging,
            digest,
        })
    }

    pub fn alive(&self) -> Result<()> {
        ensure!(
            installation::running()?.dir == self.installed,
            "Application moved during update"
        );
        Ok(())
    }

    // The recorder keeps paths to the old bundle's media tools. Keep its
    // directory open across commit so a Finder replacement at the same path
    // cannot supply those tools after an interrupted swap or failed rollback.
    pub fn resume_guard(&self) -> Result<impl FnOnce() -> Result<()> + use<>> {
        let installed = self.installed.clone();
        let original = self.original.try_clone()?;
        Ok(move || {
            check_directory(&installed, &original)
                .context("Reopen the original application before recording")
        })
    }

    pub fn commit(self) -> Result<()> {
        self.alive()?;
        self.replace(|app| {
            let bin = app.join("Contents/MacOS");
            check_application(&bin)?;
            // The command server releases its lock before the recorder has
            // finished closing the library. Wait for this process as well.
            Command::new(bin.join("clipp-dashboard"))
                .arg("--after-update")
                .arg(std::process::id().to_string())
                .spawn()
                .context("Reopen the updated dashboard")?;
            Ok(())
        })
    }

    fn replace(self, launch: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
        let next = self.staging.path().join(BUNDLE);
        ensure!(
            bundle_digest(&next)?.0 == self.digest,
            "The staged application changed after verification"
        );
        // A Finder copy or move may have replaced either directory while
        // hashing the files, or during a failed launch. A rollback must
        // never remove an unrelated app now occupying the same path.
        check_directory(&self.installed, &self.original)?;
        check_directory(&next, &self.replacement)?;
        swap(&self.installed, &next)?;
        let swapped = || -> Result<()> {
            check_directory(&self.installed, &self.replacement)?;
            check_directory(&next, &self.original)
        };
        if let Err(launch_error) = swapped().and_then(|_| launch(&self.installed)) {
            if let Err(restore_error) = swapped().and_then(|_| swap(&self.installed, &next)) {
                // Never let TempDir remove the only copy of the old app.
                let backup = self.staging.keep().join(BUNDLE);
                bail!(
                    "Update failed ({launch_error:#}). Restore {} manually ({restore_error})",
                    backup.display()
                );
            }
            return Err(launch_error).context("Restored the previous application");
        }
        Ok(())
    }
}

fn check_directory(path: &Path, expected: &File) -> Result<()> {
    let actual = path.symlink_metadata()?;
    let expected = expected.metadata()?;
    ensure!(
        actual.is_dir() && actual.dev() == expected.dev() && actual.ino() == expected.ino(),
        "Application changed during update"
    );
    Ok(())
}

fn swap(installed: &Path, staged: &Path) -> Result<()> {
    let left = CString::new(installed.as_os_str().as_bytes())?;
    let right = CString::new(staged.as_os_str().as_bytes())?;
    // SAFETY: Both NUL-terminated paths stay alive until renamex_np returns.
    if unsafe { libc::renamex_np(left.as_ptr(), right.as_ptr(), libc::RENAME_SWAP) } != 0 {
        return Err(io::Error::last_os_error()).context("Exchange the installed and staged apps");
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
