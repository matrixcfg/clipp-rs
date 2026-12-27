use super::{Staged, installation, manifest};
use crate::capture::FREE_SPACE_RESERVE;
use anyhow::{Context, Result, ensure};
use clipp_protocol::installation::Package;
use semver::Version;
use std::{
    fs::{self, File, Permissions},
    io::{self, Read, Seek},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Command,
};
use tempfile::{NamedTempFile, TempPath};

pub struct Prepared {
    package: Package,
    replacement: TempPath,
    release: Box<manifest::Release>,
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
    let package = installation::running()?.package;
    let release = manifest::parse(json, version)?;
    let parent = match &package {
        Package::AppImage(image) => image.parent(),
        Package::Debian => stage.dir.path().parent(),
    }
    .context("Missing update directory")?;
    // Keep the new image on the destination filesystem for an atomic rename.
    let mut copy = NamedTempFile::new_in(parent)?;
    copy_package(&stage.locked, copy.as_file_mut(), available_space)?;
    copy.as_file_mut().rewind()?;
    release.verify_setup(copy.as_file(), &manifest::public_key()?, || Ok(()))?;
    if matches!(package, Package::AppImage(_)) {
        copy.as_file()
            .set_permissions(Permissions::from_mode(0o755))?;
        copy.as_file().sync_all()?;
    }
    Ok(Prepared {
        package,
        replacement: copy.into_temp_path(),
        release: Box::new(release),
    })
}

impl Prepared {
    pub fn alive(&self) -> Result<()> {
        ensure!(
            installation::running()?.package == self.package,
            "Installation changed during update"
        );
        Ok(())
    }

    pub fn commit(self) -> Result<()> {
        self.alive()?;
        let verified = installation::lock(&self.replacement, false)?;
        self.release
            .verify_setup(&verified, &manifest::public_key()?, || Ok(()))?;
        match self.package {
            Package::Debian => {
                // Leave the verified file available after the engine exits.
                // The system package installer owns authorization and installation.
                let path = self.replacement.with_file_name("clipp-rs-update.deb");
                self.replacement.persist(&path)?;
                Command::new("xdg-open")
                    .arg(path)
                    .spawn()
                    .context("Open the Linux package installer")?;
            }
            Package::AppImage(image) => {
                replace(&image, self.replacement, |path| {
                    Command::new(path)
                        .arg("--after-update")
                        .env_remove("APPDIR")
                        .env_remove("APPIMAGE")
                        .spawn()?;
                    Ok(())
                })?;
            }
        }
        Ok(())
    }
}

fn replace(image: &Path, next: TempPath, launch: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let parent = image.parent().context("Missing AppImage directory")?;
    let backup = tempfile::tempdir_in(parent)?;
    let old = backup.path().join("previous");
    fs::hard_link(image, &old)?;
    next.persist(image)?;
    if let Err(error) = launch(image) {
        fs::rename(old, image).context("Restore the previous AppImage")?;
        return Err(error);
    }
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
            use std::os::fd::AsRawFd;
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

    #[test]
    fn failed_launch_restores_the_original_image() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let image = dir.path().join("clipp.AppImage");
        fs::write(&image, b"old")?;
        let next = NamedTempFile::new_in(&dir)?.into_temp_path();
        fs::write(&next, b"new")?;
        let result = replace(&image, next, |path| {
            assert_eq!(fs::read(path)?, b"new");
            anyhow::bail!("launch failed")
        });
        assert!(result.is_err());
        assert_eq!(fs::read(image)?, b"old");
        Ok(())
    }
}
