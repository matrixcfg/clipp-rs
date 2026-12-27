use super::{Staged, installation, manifest};
use crate::capture::FREE_SPACE_RESERVE;
use anyhow::{Context, Result, bail, ensure};
use clipp_protocol::installation::Package;
use rustix::{
    fs::{
        AtFlags, CWD, Mode, OFlags, RenameFlags, linkat, open, renameat, renameat_with, unlinkat,
    },
    process::{Pid, Signal, kill_process_group},
};
use semver::Version;
use std::{
    fs::{self, File, Metadata, Permissions},
    io::{self, Read, Seek, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            fs::{MetadataExt, PermissionsExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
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
const LAUNCH: &str = "launch.AppImage";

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
        let file = File::create_new(descriptor(&directory).join(SLOT))?;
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

    fn remove_owned(&self, name: &str) {
        // Quarantine inside the pinned, private directory. If anything was
        // substituted, restore its name without overwriting a later arrival.
        let dir = &self.directory;
        let owned = |entry: &str| {
            descriptor(dir)
                .join(entry)
                .symlink_metadata()
                .is_ok_and(|meta| check_file(meta, &self.file).is_ok())
        };
        if !owned(name) || renameat_with(dir, name, dir, "cleanup", RenameFlags::NOREPLACE).is_err()
        {
            return;
        }
        if owned("cleanup") {
            let _ = unlinkat(dir, "cleanup", AtFlags::empty());
        } else {
            let _ = renameat_with(dir, "cleanup", dir, name, RenameFlags::NOREPLACE);
        }
    }
}

impl Drop for LocalCopy {
    fn drop(&mut self) {
        self.remove_owned(SLOT);
        if let Ok(actual) = self.root.symlink_metadata()
            && let Ok(expected) = self.directory.metadata()
            && (actual.dev(), actual.ino()) == (expected.dev(), expected.ino())
        {
            let _ = fs::remove_dir(&self.root);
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
        Package::AppImage(image) => {
            ensure!(
                Path::new("/dev/fuse").try_exists()?,
                "Automatic AppImage updates require FUSE"
            );
            image.parent()
        }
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
                let path = next.root.with_file_name("clipp-rs-update.deb");
                check_file(next.path().symlink_metadata()?, &next.file)?;
                renameat(&next.directory, SLOT, CWD, &path)?;
                check_file(path.symlink_metadata()?, &next.file)?;
                Command::new("xdg-open")
                    .arg(path)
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

fn launch_appimage(image: &Path, next: &LocalCopy, check: &dyn Fn() -> Result<()>) -> Result<()> {
    // The Type 2 runtime resolves /proc/self/exe and opens the name again
    // to mount SquashFS. Give that lookup its own private, stable link.
    linkat(
        CWD,
        descriptor(&next.file),
        &next.directory,
        LAUNCH,
        AtFlags::SYMLINK_FOLLOW,
    )?;
    let result = (|| {
        let alias = File::from(rustix::fs::openat(
            &next.directory,
            LAUNCH,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        check_file(alias.metadata()?, &next.file)?;
        let mut command = Command::new(descriptor(&alias));
        command
            .arg0(image)
            .arg("--after-update-mounted")
            .env_remove("APPDIR")
            .env_remove("APPIMAGE")
            // Extraction mode can reuse stale files solely by matching size.
            .env_remove("APPIMAGE_EXTRACT_AND_RUN")
            .env_remove("TARGET_APPIMAGE");
        handoff(command, check)
    })();
    next.remove_owned(LAUNCH);
    result
}

fn handoff(mut command: Command, check: &dyn Fn() -> Result<()>) -> Result<()> {
    let (mut socket, peer) = UnixStream::pair()?;
    socket.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut child = command
        .stdin(OwnedFd::from(peer))
        .process_group(0)
        .spawn()?;
    drop(command);
    let result = (|| {
        let mut ready = [0];
        socket
            .read_exact(&mut ready)
            .context("Wait for the updated dashboard")?;
        ensure!(ready == *b"R", "Unexpected update acknowledgement");
        check()?;
        // The dashboard waits for our engine lock only after this commit.
        socket
            .write_all(b"C")
            .context("Confirm the updated dashboard")
    })();
    if result.is_err() {
        drop(socket);
        // Let startup abort on EOF, then stop only our launch group.
        for _ in 0..20 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return result;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
        let _ = child.kill();
        child.wait().context("Reap the aborted update")?;
    }
    result
}

fn exchange(image: &Path, dir: &File) -> Result<()> {
    renameat_with(CWD, image, dir, SLOT, RenameFlags::EXCHANGE)
        .context("Exchange the installed and staged AppImages")
}

fn recovery(original: &File) -> String {
    if let Ok(path) = descriptor(original).read_link()
        && let Ok(meta) = path.symlink_metadata()
        && check_file(meta, original).is_ok()
    {
        return format!("Previous AppImage at {}", path.display());
    }
    "Could not locate the previous AppImage".into()
}

fn replace(
    image: &Path,
    original: File,
    mut next: LocalCopy,
    mut swap: impl FnMut(&Path, &File) -> Result<()>,
    launch: impl FnOnce(&Path, &LocalCopy, &dyn Fn() -> Result<()>) -> Result<()>,
) -> Result<()> {
    let check = |installed: &File, staged: &File| -> Result<()> {
        check_file(image.symlink_metadata()?, installed).context("Installed AppImage changed")?;
        check_file(next.path().symlink_metadata()?, staged).context("Staged AppImage changed")
    };
    check(&original, &next.file)?;
    swap(image, &next.directory)?;
    let swapped = || check(&next.file, &original);
    if let Err(error) = swapped().and_then(|_| launch(image, &next, &swapped)) {
        let restore = swapped()
            .and_then(|_| swap(image, &next.directory))
            .and_then(|_| check(&original, &next.file));
        if let Err(restore_error) = restore {
            bail!(
                "Update failed ({error:#}). Could not restore the previous AppImage ({restore_error:#}). {}",
                recovery(&original)
            );
        }
        return Err(error);
    }
    // Nothing after the dashboard commit may resume the old engine. A late
    // move can only veto cleanup of the previous image.
    if swapped().is_ok() {
        next.file = original;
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
        replace(&image, original, next, exchange, |_, _, check| {
            assert_eq!(fs::read(&backup)?, b"old");
            check()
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
        let error = replace(&image, original, next, exchange, |_, _, _| {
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
            let error = replace(&image, original, next, exchange, |_, _, _| {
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
            let error = replace(&image, original, next, exchange, |_, _, _| {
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
            assert!(error.contains(&previous.display().to_string()));
            assert!(!error.contains(&target.display().to_string()));
            assert_eq!(fs::read(target)?, b"other");
            assert_eq!(fs::read(previous)?, b"old");
            assert_eq!(fs::read(if installed { &moved } else { &image })?, b"new");
        }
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
            let error = replace(&image, original, next, swap, |_, _, _| {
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
    fn startup_exit_before_acknowledgement_rolls_back() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (image, original, next) = images(dir.path())?;
        let marker = dir.path().join("pid");
        let error = replace(&image, original, next, exchange, |_, _, check| {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", r#"echo $$ > "$1"; exit 19"#, "startup"])
                .arg(&marker);
            handoff(command, check)
        })
        .unwrap_err();
        assert!(error.to_string().contains("Wait for the updated dashboard"));
        let pid = fs::read_to_string(marker)?;
        assert!(!Path::new("/proc").join(pid.trim()).try_exists()?);
        assert_eq!(fs::read(image)?, b"old");
        Ok(())
    }

    #[test]
    fn aborted_handoff_reaps_the_waiting_dashboard_and_preserves_the_backup() -> Result<()> {
        const MARKER: &str = "CLIPP_TEST_HANDOFF_PID";
        if let Some(marker) = std::env::var_os(MARKER) {
            fs::write(marker, std::process::id().to_string())?;
            assert!(clipp_protocol::installation::accept_update_handoff().is_err());
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let (image, original, next) = images(dir.path())?;
        let backup = next.root.join(SLOT);
        let moved = dir.path().join("moved");
        let marker = dir.path().join("pid");
        let error = replace(&image, original, next, exchange, |_, _, check| {
            let mut command = Command::new(std::env::current_exe()?);
            command.args(["--exact", "updates::helper::tests::aborted_handoff_reaps_the_waiting_dashboard_and_preserves_the_backup"])
                .env(MARKER, &marker);
            handoff(command, &|| {
                fs::rename(&image, &moved)?;
                fs::write(&image, b"other")?;
                check()
            })
        })
        .unwrap_err();
        let pid = fs::read_to_string(marker)?;
        assert!(!Path::new("/proc").join(pid).try_exists()?);
        assert!(error.to_string().contains(&backup.display().to_string()));
        assert_eq!(fs::read(backup)?, b"old");
        assert_eq!(fs::read(image)?, b"other");
        assert_eq!(fs::read(moved)?, b"new");
        Ok(())
    }
}
