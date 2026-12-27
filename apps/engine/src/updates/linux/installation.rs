use anyhow::{Context, Result, ensure};
use clipp_protocol::installation::Package;
use rustix::fs::{Mode, OFlags, open};
use std::{
    fs::{self, File},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::OnceLock,
};

pub struct Installation {
    pub dir: PathBuf,
    pub package: Package,
    pub original: File,
}

pub fn running() -> Result<Installation> {
    static INITIAL: OnceLock<File> = OnceLock::new();
    ensure!(
        clipp_protocol::scope()? == "app",
        "Updates are disabled in test scopes"
    );
    let package = Package::running()?;
    let dir = package.location();
    // Keep the inode we checked open across verification and replacement.
    let original = File::from(open(
        &dir,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let meta = original.metadata()?;
    ensure!(
        match package {
            Package::AppImage(_) => meta.is_file(),
            Package::Debian => meta.is_dir(),
        },
        "Unexpected installation type"
    );
    // Pin the first inode too, so its number cannot be reused after a move.
    let original = INITIAL.get_or_init(|| original);
    let initial = original.metadata()?;
    ensure!(
        (initial.dev(), initial.ino()) == (meta.dev(), meta.ino()),
        "Installation changed. Restart clipp-rs before updating"
    );
    if matches!(package, Package::AppImage(_)) {
        ensure!(
            meta.uid() == rustix::process::geteuid().as_raw(),
            "Updates require an AppImage owned by your account"
        );
    }
    Ok(Installation {
        dir,
        package,
        original: original.try_clone()?,
    })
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
            && let Ok(_guard) = lock(&entry.path().join("package"), false)
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}
