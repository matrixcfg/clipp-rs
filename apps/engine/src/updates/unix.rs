use anyhow::{Context, Result, ensure};
use rustix::fs::OFlags;
use std::{
    fs::{self, File},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};
#[cfg(target_os = "macos")]
use std::{os::unix::fs::MetadataExt, sync::OnceLock};

pub(super) const FEED: &str = "latest-v2.json";
pub(super) const STAGED_FILE: &str = "package";

#[cfg(target_os = "macos")]
pub fn check_identity(meta: &fs::Metadata) -> Result<()> {
    static INITIAL: OnceLock<(u64, u64)> = OnceLock::new();
    let identity = (meta.dev(), meta.ino());
    ensure!(
        *INITIAL.get_or_init(|| identity) == identity,
        "Installation changed. Restart clipp-rs before updating"
    );
    Ok(())
}

pub fn lock(path: &Path, directory: bool) -> Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_dir() && directory || meta.is_file() && !directory,
        "Unexpected update cache entry"
    );
    file.try_lock().context("Update already in progress")?;
    Ok(file)
}

pub fn clean_staging(root: &Path) {
    let cache = root.join("updates");
    let Ok(_lock) = lock(&cache, true) else {
        return;
    };
    let Ok(entries) = fs::read_dir(cache) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|n| n.strip_prefix("job-")) else {
            continue;
        };
        if suffix.len() == 6
            && suffix.bytes().all(|c| c.is_ascii_alphanumeric())
            && entry.file_type().is_ok_and(|t| t.is_dir())
            && let Ok(_guard) = lock(&entry.path().join(STAGED_FILE), false)
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[test]
fn cleanup_skips_active_jobs_and_symbolic_links() -> Result<()> {
    let root = tempfile::tempdir()?;
    let cache = root.path().join("updates");
    let active = cache.join("job-ABC123");
    let abandoned = cache.join("job-000001");
    for path in [&active, &abandoned] {
        fs::create_dir_all(path)?;
        File::create(path.join(STAGED_FILE))?;
    }
    let outside = root.path().join("outside");
    fs::create_dir(&outside)?;
    File::create(outside.join(STAGED_FILE))?;
    std::os::unix::fs::symlink(&outside, cache.join("job-654321"))?;
    let guard = lock(&active.join(STAGED_FILE), false)?;
    clean_staging(root.path());
    assert!(active.exists());
    assert!(!abandoned.exists());
    assert!(outside.join(STAGED_FILE).exists());
    drop(guard);
    clean_staging(root.path());
    assert!(!active.exists());
    Ok(())
}
