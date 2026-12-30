use super::{Staged, installation, manifest};
use crate::capture::FREE_SPACE_RESERVE;
use anyhow::{Context, Result, bail, ensure};
use clipp_protocol::installation::Package;
use rustix::fs::{
    AtFlags, CWD, Mode, OFlags, RenameFlags, open, openat, renameat, renameat_with, unlinkat,
};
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
    directory: File,
    root: PathBuf,
}

const SLOT: &str = "package";

fn descriptor(file: &File) -> PathBuf {
    format!("/proc/self/fd/{}", file.as_raw_fd()).into()
}

impl LocalCopy {
    fn new(parent: &Path) -> Result<Self> {
        let root = tempfile::Builder::new()
            .prefix(".clipp-rs-update-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(parent)?
            .keep();
        let result = Self::open_private(&root);
        if result.is_err() {
            // Never recursively delete a directory that may now hold another entry.
            let _ = fs::remove_dir(root);
        }
        result
    }

    fn open_private(root: &Path) -> Result<Self> {
        let directory = File::from(open(
            root,
            OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let meta = directory.metadata()?;
        ensure!(
            meta.uid() == rustix::process::geteuid().as_raw() && meta.mode() & 0o077 == 0,
            "Update directory must be private"
        );
        // Debian packages keep this mode when published outside the private directory.
        let file = File::from(openat(
            &directory,
            SLOT,
            OFlags::CREATE | OFlags::EXCL | OFlags::RDWR | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        Ok(Self {
            file,
            directory,
            root: root.to_owned(),
        })
    }

    fn path(&self) -> PathBuf {
        descriptor(&self.directory).join(SLOT)
    }

    fn lock_read_only(&mut self) -> Result<()> {
        let locked = installation::lock(&self.path(), false)?;
        check_file(locked.metadata()?, &self.file)?;
        // An executable cannot be launched while it is open for writing.
        self.file = locked;
        Ok(())
    }

    fn publish_debian(&self) -> Result<PathBuf> {
        let path = self.root.with_file_name("clipp-rs-update.deb");
        check_file(self.path().symlink_metadata()?, &self.file)?;
        renameat(&self.directory, SLOT, CWD, &path)?;
        check_file(path.symlink_metadata()?, &self.file)?;
        Ok(path)
    }

    fn remove_owned(&self) {
        // Quarantine inside the pinned, private directory. If anything was
        // substituted, restore its name without overwriting a later arrival.
        let dir = &self.directory;
        let owned = |entry: &str| {
            descriptor(dir)
                .join(entry)
                .symlink_metadata()
                .is_ok_and(|meta| check_file(meta, &self.file).is_ok())
        };
        if !owned(SLOT) || renameat_with(dir, SLOT, dir, "cleanup", RenameFlags::NOREPLACE).is_err()
        {
            return;
        }
        if owned("cleanup") {
            let _ = unlinkat(dir, "cleanup", AtFlags::empty());
        } else {
            let _ = renameat_with(dir, "cleanup", dir, SLOT, RenameFlags::NOREPLACE);
        }
    }
}

impl Drop for LocalCopy {
    fn drop(&mut self) {
        self.remove_owned();
        if let Ok(actual) = self.root.symlink_metadata()
            && let Ok(expected) = self.directory.metadata()
            && same_file(&actual, &expected)
        {
            let _ = fs::remove_dir(&self.root);
        }
    }
}

fn same_file(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

fn check_file(actual: Metadata, expected: &File) -> Result<()> {
    ensure!(
        actual.is_file() && same_file(&actual, &expected.metadata()?),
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
            self.replacement.path().symlink_metadata()?,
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
                Command::new("xdg-open")
                    .arg(next.publish_debian()?)
                    .spawn()
                    .context("Open the Linux package installer")?;
            }
            Package::AppImage(image) => replace(
                &image,
                self.installation.original,
                next,
                exchange,
                launch_appimage,
            )?,
        }
        Ok(())
    }
}

fn launch_appimage(image: &Path, verified: &File) -> Result<()> {
    // Bind exec to the checked file. The AppImage runtime still owns mounting
    // or extraction, and the dashboard starts its own recorder as usual.
    Command::new(descriptor(verified))
        .arg0(image)
        .arg("--after-update")
        .env_remove("APPDIR")
        .env_remove("APPIMAGE")
        .env_remove("TARGET_APPIMAGE")
        .spawn()?;
    Ok(())
}

fn exchange(image: &Path, dir: &File) -> Result<()> {
    renameat_with(CWD, image, dir, SLOT, RenameFlags::EXCHANGE)
        .context("Exchange the installed and staged AppImages")
}

fn verified_name(file: &File) -> Option<PathBuf> {
    let path = descriptor(file).read_link().ok()?;
    let named = path.symlink_metadata().ok()?;
    let held = file.metadata().ok()?;
    same_file(&named, &held).then_some(path)
}

fn recovery(original: &File, next: &LocalCopy) -> String {
    let mut previous = verified_name(original);
    let mut displaced = None;
    // A rename between the last check and the exchange can displace an
    // unrelated entry into the private directory. Identify it separately.
    if let Ok(entry) = openat(
        &next.directory,
        SLOT,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        let entry = File::from(entry);
        if let (Ok(meta), Ok(old)) = (entry.metadata(), original.metadata()) {
            if same_file(&meta, &old) {
                // The original descriptor may refer to a removed hard link.
                previous = previous.or_else(|| verified_name(&entry));
            } else if next
                .file
                .metadata()
                .is_ok_and(|new| !same_file(&meta, &new))
            {
                displaced = verified_name(&entry);
            }
        }
    }
    let mut message = match previous {
        Some(path) => format!("Previous AppImage at {}", path.display()),
        None => "Could not locate the previous AppImage".into(),
    };
    if let Some(path) = displaced {
        message.push_str(&format!(". Other entry retained at {}", path.display()));
    }
    message
}

fn replace(
    image: &Path,
    original: File,
    mut next: LocalCopy,
    mut swap: impl FnMut(&Path, &File) -> Result<()>,
    launch: impl FnOnce(&Path, &File) -> Result<()>,
) -> Result<()> {
    let check = |installed: &File, staged: &File| -> Result<()> {
        check_file(image.symlink_metadata()?, installed).context("Installed AppImage changed")?;
        check_file(next.path().symlink_metadata()?, staged).context("Staged AppImage changed")
    };
    check(&original, &next.file)?;
    swap(image, &next.directory)?;
    let swapped = || check(&next.file, &original);
    if let Err(error) = swapped().and_then(|_| launch(image, &next.file)) {
        let restore = swapped()
            .and_then(|_| swap(image, &next.directory))
            .and_then(|_| check(&original, &next.file));
        if let Err(restore_error) = restore {
            bail!(
                "Update failed ({error:#}). Rollback failed ({restore_error:#}). {}",
                recovery(&original, &next)
            );
        }
        return Err(error);
    }
    // A successful spawn commits the update. A late move can veto cleanup
    // but must not restart the old engine while the new dashboard waits.
    if swapped().is_ok() {
        next.file = original;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_debian_package_is_private() -> Result<()> {
        const CHILD_DIR: &str = "CLIPP_TEST_DEB_DIR";
        if let Some(root) = std::env::var_os(CHILD_DIR) {
            let cache = PathBuf::from(root).join("cache");
            fs::create_dir(&cache)?;
            let mut copy = LocalCopy::new(&cache)?;
            fs::write(copy.path(), b"package")?;
            copy.lock_read_only()?;
            copy.publish_debian()?;
            return Ok(());
        }

        // The umask is process-wide. Only change it in the isolated child.
        let dir = tempfile::tempdir()?;
        let status = Command::new("/bin/sh")
            .args(["-c", r#"umask 000 && exec "$@""#, "sh"])
            .arg(std::env::current_exe()?)
            .args([
                "--exact",
                "updates::linux::helper::tests::published_debian_package_is_private",
            ])
            .env(CHILD_DIR, dir.path())
            .status()?;
        assert!(status.success());
        let published = dir.path().join("cache/clipp-rs-update.deb");
        assert_eq!(fs::read(&published)?, b"package");
        assert_eq!(published.symlink_metadata()?.mode() & 0o777, 0o600);
        Ok(())
    }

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
        fs::write(next.path(), b"new")?;
        next.lock_read_only()?;
        Ok((image, original, next))
    }

    #[test]
    fn successful_launch_removes_only_the_displaced_image() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (image, original, next) = images(dir.path())?;
        let backup = next.root.join(SLOT);
        replace(&image, original, next, exchange, |path, verified| {
            assert_eq!(fs::read(&backup)?, b"old");
            check_file(path.symlink_metadata()?, verified)
        })?;
        assert_eq!(fs::read(image)?, b"new");
        assert!(!backup.try_exists()?);
        Ok(())
    }

    #[test]
    fn failed_launch_restores_the_original_image() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (image, original, next) = images(dir.path())?;
        let backup = next.root.join(SLOT);
        let error = replace(&image, original, next, exchange, |_, _| {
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
                next.root.join(SLOT)
            };
            let moved = dir.path().join("moved");
            fs::rename(&target, &moved)?;
            fs::write(&target, b"other")?;
            let error = replace(&image, original, next, exchange, |_, _| {
                panic!("unexpected launch")
            })
            .unwrap_err();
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
            let backup = next.root.join(SLOT);
            let target = if installed { &image } else { &backup };
            let moved = dir.path().join("moved");
            let error = replace(&image, original, next, exchange, |_, _| {
                assert_eq!(fs::read(&image)?, b"new");
                fs::rename(target, &moved)?;
                fs::write(target, b"other")?;
                bail!("launch failed")
            })
            .unwrap_err()
            .to_string();
            assert!(error.contains("launch failed"));
            assert!(error.contains("File changed during update"));
            let previous = if installed { &backup } else { &moved };
            assert!(error.contains(&format!("Previous AppImage at {}", previous.display())));
            assert!(!error.contains(&format!("Previous AppImage at {}", target.display())));
            assert_eq!(fs::read(target)?, b"other");
            assert_eq!(fs::read(previous)?, b"old");
            assert_eq!(fs::read(if installed { &moved } else { &image })?, b"new");
        }
        Ok(())
    }

    #[test]
    fn failed_rollback_finds_the_relinked_image_in_the_backup_slot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (image, original, next) = images(dir.path())?;
        let backup = next.root.join(SLOT);
        let link = dir.path().join("link");
        fs::hard_link(&image, &link)?;
        fs::remove_file(&image)?;
        fs::rename(&link, &image)?;
        assert!(verified_name(&original).is_none());
        let error = replace(&image, original, next, exchange, |path, _| {
            fs::rename(path, &link)?;
            bail!("launch failed")
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains("launch failed"));
        assert!(error.contains(&format!("Previous AppImage at {}", backup.display())));
        assert_eq!(fs::read(backup)?, b"old");
        assert_eq!(fs::read(link)?, b"new");
        Ok(())
    }

    #[test]
    fn failed_exchange_preserves_the_original_in_either_direction() -> Result<()> {
        for fail_at in [1, 2] {
            let dir = tempfile::tempdir()?;
            let (image, original, next) = images(dir.path())?;
            let backup = next.root.join(SLOT);
            let mut calls = 0;
            let swap = |path: &Path, directory: &File| {
                calls += 1;
                if calls == fail_at {
                    return exchange(&dir.path().join("missing"), directory);
                }
                exchange(path, directory)
            };
            let error = replace(&image, original, next, swap, |_, _| {
                assert_eq!(fail_at, 2);
                bail!("launch failed")
            })
            .unwrap_err()
            .to_string();
            assert_eq!(calls, fail_at);
            assert!(error.contains("Exchange the installed and staged AppImages"));
            if fail_at == 1 {
                assert_eq!(fs::read(&image)?, b"old");
                assert!(!backup.try_exists()?);
            } else {
                assert!(error.contains("launch failed"));
                assert!(error.contains(&backup.display().to_string()));
                assert_eq!(fs::read(&backup)?, b"old");
                assert_eq!(fs::read(&image)?, b"new");
            }
        }
        Ok(())
    }

    #[test]
    fn cleanup_preserves_substituted_entries_and_directories() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (_, _, next) = images(dir.path())?;
        let root = next.root.clone();
        let moved = dir.path().join("moved");
        fs::rename(&root, &moved)?;
        fs::create_dir(&root)?;
        fs::write(root.join(SLOT), b"other directory")?;
        fs::rename(moved.join(SLOT), moved.join("saved"))?;
        fs::write(moved.join(SLOT), b"other file")?;
        drop(next);
        assert_eq!(fs::read(root.join(SLOT))?, b"other directory");
        assert_eq!(fs::read(moved.join(SLOT))?, b"other file");
        assert_eq!(fs::read(moved.join("saved"))?, b"new");
        Ok(())
    }

    #[test]
    fn either_exchange_reports_a_displaced_file_separately_from_the_previous_image() -> Result<()> {
        for race_at in [1, 2] {
            let dir = tempfile::tempdir()?;
            let (image, original, next) = images(dir.path())?;
            let moved = dir.path().join("moved");
            let displaced = next.root.join(SLOT);
            let mut calls = 0;
            let swap = |path: &Path, directory: &File| {
                calls += 1;
                if calls == race_at {
                    fs::rename(path, &moved)?;
                    fs::write(path, b"other")?;
                }
                exchange(path, directory)
            };
            let error = replace(&image, original, next, swap, |_, _| {
                assert_eq!(race_at, 2);
                bail!("launch failed")
            })
            .unwrap_err()
            .to_string();
            assert_eq!(calls, race_at);
            let (previous, new) = if race_at == 1 {
                (&moved, &image)
            } else {
                assert!(error.contains("launch failed"));
                (&image, &moved)
            };
            assert!(error.contains(&format!("Previous AppImage at {}", previous.display())));
            assert!(error.contains(&format!("Other entry retained at {}", displaced.display())));
            assert_eq!(fs::read(previous)?, b"old");
            assert_eq!(fs::read(displaced)?, b"other");
            assert_eq!(fs::read(new)?, b"new");
        }
        Ok(())
    }

    #[test]
    fn late_move_after_spawn_preserves_the_backup_without_resuming_the_old_engine() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (image, original, next) = images(dir.path())?;
        let backup = next.root.join(SLOT);
        let moved = dir.path().join("moved");
        replace(&image, original, next, exchange, |path, _| {
            fs::rename(path, &moved)?;
            fs::write(path, b"other")?;
            Ok(())
        })?;
        assert_eq!(fs::read(backup)?, b"old");
        assert_eq!(fs::read(image)?, b"other");
        assert_eq!(fs::read(moved)?, b"new");
        Ok(())
    }
}
