//! A surviving FFmpeg can still publish the last segment after engine.lock
//! is released. Each run has one writer, established before its first job.
use crate::capture::spool::optional_metadata;
use anyhow::{Context, Result, ensure};
use rustix::{fs::OFlags, io::Errno};
use std::{
    fs::{File, TryLockError},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const LOCK: &str = "writer.lock";
const LOCAL: &[u8; 6] = b"local\n";

pub(super) fn lease(run: &Path) -> Result<File> {
    let file = File::create_new(run.join(LOCK))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::Error(e))
            if Errno::from_io_error(&e).is_some_and(|code| {
                [Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOSYS, Errno::NOLCK].contains(&code)
            }) =>
        {
            local_lease(file, &crate::storage::data_root()?)
        }
        Err(e) => Err(e.into()),
    }
}

// Custom libraries can live on volumes without flock. Mark the run and
// use the same local volume as engine.lock. A later capture can start
// even if an earlier writer is still draining.
fn local_lease(mut marker: File, root: &Path) -> Result<File> {
    let local = open(root, true)?;
    local.try_lock_shared()?;
    marker.write_all(LOCAL)?;
    Ok(local)
}

fn open(dir: &Path, create: bool) -> Result<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(dir.join(LOCK))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && (!create || meta.len() == 0),
        "Invalid recording writer lease"
    );
    Ok(file)
}

fn recorded_lease(
    run: &Path,
    local_root: impl FnOnce() -> Result<PathBuf>,
) -> Result<Option<File>> {
    let Some(meta) = optional_metadata(&run.join(LOCK))? else {
        return Ok(None); // Older runs have no lease.
    };
    ensure!(meta.is_file(), "Invalid recording writer lease");
    let mut file = open(run, false).context("Opening recording writer lease")?;
    let len = file.metadata()?.len();
    if len != 0 {
        ensure!(len == LOCAL.len() as u64, "Invalid recording writer lease");
        let mut marker = [0; LOCAL.len()];
        file.read_exact(&mut marker)?;
        ensure!(&marker == LOCAL, "Invalid recording writer lease");
        file = open(&local_root()?, false).context("Opening local writer lease")?;
        ensure!(file.metadata()?.len() == 0, "Invalid local writer lease");
    }
    Ok(Some(file))
}

pub(in crate::capture) fn wait(run: &Path, deadline: Instant) -> Result<()> {
    let Some(file) = recorded_lease(run, crate::storage::data_root)? else {
        return Ok(());
    };
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                ensure!(
                    !remaining.is_zero(),
                    "Previous recording writer is still active"
                );
                std::thread::sleep(remaining.min(Duration::from_millis(20)));
            }
            Err(e) => return Err(e).context("Checking recording writer lease"),
        }
    }
}

#[test]
fn custom_volume_lease_requires_the_local_writers_to_finish() -> Result<()> {
    let root = tempfile::tempdir()?;
    let run = tempfile::tempdir()?;
    let read = || recorded_lease(run.path(), || Ok(root.path().to_owned()));
    let writer = local_lease(File::create_new(run.path().join(LOCK))?, root.path())?;
    let lease = read()?.unwrap();
    assert!(matches!(lease.try_lock(), Err(TryLockError::WouldBlock)));
    drop(writer);
    lease.try_lock()?;
    drop(lease);
    std::fs::remove_file(root.path().join(LOCK))?;
    assert!(read().is_err());
    Ok(())
}
