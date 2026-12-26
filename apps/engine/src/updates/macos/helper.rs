use super::{installation, manifest};
use anyhow::{Context, Result, bail, ensure};
use semver::Version;
use sha2::{Digest, Sha256};
use std::{
    ffi::CString,
    fs::{self, File},
    io::{self, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tempfile::TempDir;

const BUNDLE: &str = "clipp-rs.app";

pub struct Prepared {
    installed: PathBuf,
    staging: TempDir,
    digest: [u8; 32],
}

pub async fn prepare(stage: TempDir, version: &Version, json: &[u8]) -> Result<Prepared> {
    let installed = installation::running()?.dir;
    let release = manifest::parse(json, version)?;
    let image = stage.path().join("package");
    // The download was checked before offering installation. Verify the
    // private file again before handing any bytes to the disk image driver.
    release.verify_setup(File::open(&image)?, &manifest::public_key()?, || Ok(()))?;
    unpack(&image, version, installed)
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
        let digest = bundle_digest(&mounted)?;
        run(Command::new("/usr/bin/ditto").arg(&mounted).arg(&next))?;
        Ok(digest)
    })();
    run(Command::new("/usr/bin/hdiutil")
        .arg("detach")
        .arg(mount.path()))?;
    let digest = copy?;
    validate(&next, version)?;
    Ok(Prepared {
        installed,
        staging,
        digest,
    })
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

fn validate(app: &Path, version: &Version) -> Result<()> {
    run(Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(app))?;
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
        File::open(&file)?.read_exact(&mut header)?;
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
fn bundle_digest(app: &Path) -> Result<[u8; 32]> {
    fn hash(path: &Path, digest: &mut Sha256) -> Result<()> {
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
                hash(&entry.path(), digest)?;
            } else {
                ensure!(
                    meta.is_file(),
                    "Unexpected link or device in the application"
                );
                digest.update(b"f");
                digest.update((meta.mode() & 0o111).to_le_bytes());
                digest.update(meta.len().to_le_bytes());
                ensure!(
                    io::copy(&mut File::open(entry.path())?, digest)? == meta.len(),
                    "Application changed while verifying"
                );
            }
        }
        Ok(())
    }
    let mut digest = Sha256::new();
    hash(app, &mut digest)?;
    Ok(digest.finalize().into())
}

impl Prepared {
    pub fn alive(&self) -> Result<()> {
        ensure!(
            installation::running()?.dir == self.installed,
            "Application moved during update"
        );
        Ok(())
    }

    pub fn commit(self) -> Result<()> {
        self.alive()?;
        self.replace(|app| {
            let bin = app.join("Contents/MacOS");
            run(Command::new(bin.join("clipp-engine")).arg("--update-public-key"))?;
            // The new dashboard waits for both old instance locks before
            // connecting to a recorder or showing a window.
            Command::new(bin.join("clipp-dashboard"))
                .arg("--after-update")
                .spawn()
                .context("Reopen the updated dashboard")?;
            Ok(())
        })
    }

    fn replace(self, launch: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
        let next = self.staging.path().join(BUNDLE);
        ensure!(
            bundle_digest(&next)? == self.digest,
            "The staged application changed after verification"
        );
        swap(&self.installed, &next)?;
        if let Err(launch_error) = launch(&self.installed) {
            if let Err(restore_error) = swap(&self.installed, &next) {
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
