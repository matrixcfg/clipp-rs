#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

pub(crate) use platform::publish_new;
pub(super) use platform::{delete_managed, open_import_source};
use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) fn data_root() -> anyhow::Result<PathBuf> {
    let scope = clipp_protocol::scope()?;
    let base = platform::data_dir()?;
    Ok(if scope == "app" {
        base.join("clipp-rs")
    } else {
        base.join("clipp-rs-tests").join(scope)
    })
}

pub(super) fn recording_name(filename: &str) -> Option<(&str, &str)> {
    let id = filename.strip_suffix(".mp4")?;
    if !valid_media_name(id, filename) {
        return None;
    }
    let (prefix, _) = id.split_once('-')?;
    match prefix {
        "Clip" => Some((id, "clip")),
        "Session" => Some((id, "session")),
        _ => None,
    }
}

pub(super) fn valid_media_name(id: &str, filename: &str) -> bool {
    let Some((prefix, token)) = id.split_once('-') else {
        return false;
    };
    let extension = match prefix {
        "Clip" | "Session" | "Import" | "Edit" => ".mp4",
        "Screenshot" => ".png",
        _ => return false,
    };
    filename.strip_suffix(extension) == Some(id)
        && token.len() <= 64
        && token.split('-').all(|segment| {
            !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

pub(super) fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{nanos:x}-{:x}-{:x}",
        std::process::id(),
        FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

pub(super) fn copy_new(source: &Path, target: &Path) -> io::Result<()> {
    let mut source = File::open(source)?;
    let mut target_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    let result = io::copy(&mut source, &mut target_file).and_then(|_| target_file.sync_all());
    if result.is_err() {
        drop(target_file);
        let _ = fs::remove_file(target);
    }
    result.map(|_| ())
}

#[test]
fn publication_never_replaces_a_destination_or_loses_a_pending_save() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let pending = dir.path().join("Clip-a.part");
    let target = dir.path().join("Clip-a.mp4");
    fs::write(&pending, b"pending")?;
    fs::write(&target, b"existing")?;

    assert!(publish_new(&pending, &target).is_err());
    assert_eq!(fs::read(&target)?, b"existing");
    assert_eq!(fs::read(&pending)?, b"pending");

    let recovered = dir.path().join("Clip-b.mp4");
    publish_new(&pending, &recovered)?;
    assert!(!pending.try_exists()?);
    assert_eq!(fs::read(&recovered)?, b"pending");
    Ok(())
}
