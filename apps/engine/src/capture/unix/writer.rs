//! FFmpeg may outlive engine.lock and still be publishing its last segment.
use crate::capture::spool::optional_metadata;
use anyhow::{Context, Result, ensure};
use rustix::fs::OFlags;
use std::{
    fs::{File, TryLockError},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::{Duration, Instant},
};

const LOCK: &str = "writer.lock";

pub(super) fn lease(run: &Path) -> Result<File> {
    let file = File::create_new(run.join(LOCK)).context("Creating recording writer lease")?;
    file.try_lock().context(
        "Could not lock the recording run. The recording folder must support file locking",
    )?;
    Ok(file)
}

pub(in crate::capture) fn wait(run: &Path, deadline: Instant) -> Result<()> {
    let path = run.join(LOCK);
    let Some(entry) = optional_metadata(&path)? else {
        return Ok(()); // Older runs have no lease.
    };
    ensure!(entry.is_file(), "Invalid recording writer lease");
    let file = File::options()
        .read(true)
        .write(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .context("Opening recording writer lease")?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.len() == 0
            && (meta.dev(), meta.ino()) == (entry.dev(), entry.ino()),
        "Invalid recording writer lease"
    );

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
