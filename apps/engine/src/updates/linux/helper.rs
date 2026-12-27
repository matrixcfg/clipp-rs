use super::{Staged, installation, manifest};
use crate::capture::FREE_SPACE_RESERVE;
use anyhow::{Context, Result, bail, ensure};
use clipp_protocol::installation::Package;
use rustix::fs::{CWD, RenameFlags, renameat_with};
use semver::Version;
use std::{
    fs::{self, File, Metadata, Permissions},
    io::{self, Read, Seek},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::Command,
};

pub struct Prepared {
    installation: installation::Installation,
    replacement: LocalCopy,
    release: Box<manifest::Release>,
}

struct LocalCopy {
    file: File,
    path: PathBuf,
}

impl LocalCopy {
    fn new(parent: &Path) -> Result<Self> {
        // A TempPath would unlink whatever occupies this name on drop, even
        // the only remaining copy of the old AppImage after an exchange.
        let (file, path) = tempfile::Builder::new()
            .prefix(".clipp-rs-update-")
            .tempfile_in(parent)?
            .keep()?;
        Ok(Self { file, path })
    }

    fn lock_read_only(&mut self) -> Result<()> {
        let locked = installation::lock(&self.path, false)?;
        check_file(locked.metadata()?, &self.file)?;
        // An executable cannot be launched while it is open for writing.
        self.file = locked;
        Ok(())
    }
}

impl Drop for LocalCopy {
    fn drop(&mut self) {
        if self
            .path
            .symlink_metadata()
            .is_ok_and(|meta| check_file(meta, &self.file).is_ok())
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn check_file(actual: Metadata, expected: &File) -> Result<()> {
    let expected = expected.metadata()?;
    ensure!(
        actual.is_file() && actual.dev() == expected.dev() && actual.ino() == expected.ino(),
        "File changed during update"
    );
    Ok(())
}

fn available_space(file: &File) -> Result<u64> {
    let stats = rustix::fs::fstatvfs(file)?;
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}

fn copy_package(
    mut source: &File,
    copy: &mut File,
    mut available: impl FnMut(&File) -> Result<u64>,
) -> Result<()> {
    // The verified download still occupies space and capture is still running.
    // Check the full remaining cost on the open destination, including after sync.
    source.rewind()?;
    let mut remaining = source.metadata()?.len();
    ensure!(remaining <= manifest::SETUP_LIMIT, "Setup exceeds 512 MiB");
    let mut check_space = |file: &File, remaining| {
        ensure!(
            available(file)?.saturating_sub(remaining) > FREE_SPACE_RESERVE,
            "Not enough space to prepare the update safely"
        );
        Ok(())
    };
    while remaining > 0 {
        check_space(copy, remaining)?;
        let chunk = remaining.min(1024 * 1024);
        ensure!(
            io::copy(&mut source.take(chunk), copy)? == chunk,
            "Incomplete update package"
        );
        remaining -= chunk;
    }
    copy.sync_data()?;
    check_space(copy, 0)
}

pub async fn prepare(stage: &Staged, version: &Version, json: &[u8]) -> Result<Prepared> {
    let installation = installation::running()?;
    let release = manifest::parse(json, version)?;
    let parent = match &installation.package {
        Package::AppImage(image) => image.parent(),
        Package::Debian => stage.dir.path().parent(),
    }
    .context("Missing update directory")?;
    // Keep the new image on the destination filesystem for an atomic rename.
    let mut copy = LocalCopy::new(parent)?;
    copy_package(&stage.locked, &mut copy.file, available_space)?;
    copy.lock_read_only()?;
    release.verify_setup(&copy.file, &manifest::public_key()?, || Ok(()))?;
    if matches!(installation.package, Package::AppImage(_)) {
        copy.file.set_permissions(Permissions::from_mode(0o755))?;
        copy.file.sync_all()?;
    }
    Ok(Prepared {
        installation,
        replacement: copy,
        release: Box::new(release),
    })
}

impl Prepared {
    pub fn alive(&self) -> Result<()> {
        ensure!(
            installation::running()?.package == self.installation.package,
            "Installation changed during update"
        );
        check_file(
            self.replacement.path.symlink_metadata()?,
            &self.replacement.file,
        )
    }

    pub fn commit(self) -> Result<()> {
        self.alive()?;
        let mut next = self.replacement;
        next.file.rewind()?;
        self.release
            .verify_setup(&next.file, &manifest::public_key()?, || Ok(()))?;
        match self.installation.package {
            Package::Debian => {
                // Leave the verified file available after the engine exits.
                // The system package installer owns authorization and installation.
                let path = next.path.with_file_name("clipp-rs-update.deb");
                check_file(next.path.symlink_metadata()?, &next.file)?;
                fs::rename(&next.path, &path)?;
                check_file(path.symlink_metadata()?, &next.file)?;
                Command::new("xdg-open")
                    .arg(path)
                    .spawn()
                    .context("Open the Linux package installer")?;
            }
            Package::AppImage(image) => {
                replace(&image, self.installation.original, next, |verified| {
                    launch_appimage(&image, verified)?;
                    Ok(())
                })?
            }
        }
        Ok(())
    }
}

fn launch_appimage(image: &Path, verified: &File) -> io::Result<std::process::Child> {
    // Exec the verified inode even if the name changes before spawn. The
    // AppImage runtime still sees the installed path as its invocation name.
    Command::new(format!("/proc/self/fd/{}", verified.as_raw_fd()))
        .arg0(image)
        .arg("--after-update")
        .env_remove("APPDIR")
        .env_remove("APPIMAGE")
        .spawn()
}

fn replace(
    image: &Path,
    original: File,
    mut next: LocalCopy,
    launch: impl FnOnce(&File) -> Result<()>,
) -> Result<()> {
    let check = |installed: &File, staged: &File| -> Result<()> {
        check_file(image.symlink_metadata()?, installed).context("Installed AppImage changed")?;
        check_file(next.path.symlink_metadata()?, staged).context("Staged AppImage changed")
    };
    // Neither direction of the exchange unlinks a last-moment arrival.
    let exchange = || {
        renameat_with(CWD, image, CWD, &next.path, RenameFlags::EXCHANGE)
            .context("Exchange the installed and staged AppImages")
    };
    check(&original, &next.file)?;
    exchange()?;
    let swapped = || check(&next.file, &original);
    if let Err(error) = swapped().and_then(|_| launch(&next.file)) {
        let restore = swapped()
            .and_then(|_| exchange())
            .and_then(|_| check(&original, &next.file));
        if let Err(restore_error) = restore {
            bail!(
                "Update failed ({error:#}). Could not restore the previous AppImage ({restore_error:#}). Check {} for recovery",
                next.path.display()
            );
        }
        return Err(error);
    }
    swapped().with_context(|| format!("Check {} for recovery", next.path.display()))?;
    // Only successful launch and a final identity check authorize old-file cleanup.
    next.file = original;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_budgets_the_entire_remaining_copy_on_the_destination() -> Result<()> {
        let mut source = tempfile::tempfile()?;
        let size = (1 << 20) + 1;
        source.set_len(size)?;
        source.seek(io::SeekFrom::End(0))?;
        for (space, written, succeeds) in [
            (vec![size], 0, false),
            (vec![size + 1, 1], size - 1, false),
            (vec![size + 1, 2, 0], size, false),
            (vec![size + 1, 2, 1], size, true),
        ] {
            let mut copy = tempfile::tempfile()?;
            let destination = copy.as_raw_fd();
            let mut space = space.into_iter();
            let result = copy_package(&source, &mut copy, |file| {
                assert_eq!(file.as_raw_fd(), destination);
                Ok(FREE_SPACE_RESERVE + space.next().unwrap())
            });
            assert!(space.next().is_none());
            assert_eq!(copy.metadata()?.len(), written);
            assert_eq!(result.is_ok(), succeeds);
        }
        Ok(())
    }

    fn images(dir: &Path) -> Result<(PathBuf, File, LocalCopy)> {
        let image = dir.join("clipp.AppImage");
        fs::write(&image, b"old")?;
        let original = File::open(&image)?;
        let mut next = LocalCopy::new(dir)?;
        fs::write(&next.path, b"new")?;
        next.lock_read_only()?;
        Ok((image, original, next))
    }

    #[test]
    fn successful_launch_removes_only_the_displaced_image() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (image, original, next) = images(dir.path())?;
        let backup = next.path.clone();
        replace(&image, original, next, |verified| {
            assert_eq!(fs::read(&backup)?, b"old");
            check_file(image.symlink_metadata()?, verified)
        })?;
        assert_eq!(fs::read(image)?, b"new");
        assert!(!backup.try_exists()?);
        Ok(())
    }

    #[test]
    fn failed_launch_restores_the_original_image() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (image, original, next) = images(dir.path())?;
        let backup = next.path.clone();
        let error = replace(&image, original, next, |_| {
            assert_eq!(fs::read(&image)?, b"new");
            bail!("launch failed")
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "launch failed");
        assert_eq!(fs::read(image)?, b"old");
        assert!(!backup.try_exists()?);
        Ok(())
    }

    #[test]
    fn substitution_during_verification_stops_before_exchange() -> Result<()> {
        for installed in [true, false] {
            let dir = tempfile::tempdir()?;
            let (image, original, next) = images(dir.path())?;
            let target = if installed {
                image.clone()
            } else {
                next.path.clone()
            };
            let moved = dir.path().join("moved");
            fs::rename(&target, &moved)?;
            fs::write(&target, b"other")?;
            let error =
                replace(&image, original, next, |_| panic!("unexpected launch")).unwrap_err();
            assert!(format!("{error:#}").contains("File changed during update"));
            assert_eq!(fs::read(&target)?, b"other");
            assert_eq!(fs::read(if installed { &moved } else { &image })?, b"old");
        }
        Ok(())
    }

    #[test]
    fn failed_restore_preserves_both_files_and_reports_the_recovery_path() -> Result<()> {
        for installed in [true, false] {
            let dir = tempfile::tempdir()?;
            let (image, original, next) = images(dir.path())?;
            let backup = next.path.clone();
            let target = if installed { &image } else { &backup };
            let moved = dir.path().join("moved");
            let error = replace(&image, original, next, |_| {
                assert_eq!(fs::read(&image)?, b"new");
                fs::rename(target, &moved)?;
                fs::write(target, b"other")?;
                bail!("launch failed")
            })
            .unwrap_err()
            .to_string();
            assert!(error.contains("launch failed"));
            assert!(error.contains("File changed during update"));
            assert!(error.contains(&backup.display().to_string()));
            assert_eq!(fs::read(target)?, b"other");
            assert_eq!(fs::read(if installed { &backup } else { &moved })?, b"old");
            assert_eq!(fs::read(if installed { &moved } else { &image })?, b"new");
        }
        Ok(())
    }

    #[test]
    fn a_late_move_during_launch_keeps_the_old_image_for_recovery() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (image, original, next) = images(dir.path())?;
        let backup = next.path.clone();
        let moved = dir.path().join("moved");
        let error = replace(&image, original, next, |verified| {
            fs::rename(&image, &moved)?;
            fs::write(&image, b"other")?;
            check_file(moved.symlink_metadata()?, verified)
        })
        .unwrap_err();
        assert!(error.to_string().contains(&backup.display().to_string()));
        assert_eq!(fs::read(backup)?, b"old");
        assert_eq!(fs::read(image)?, b"other");
        assert_eq!(fs::read(moved)?, b"new");
        Ok(())
    }
}
