pub use crate::updates::unix::{clean_staging, lock};
use anyhow::{Result, ensure};
use clipp_protocol::installation::Package;
use rustix::fs::{Mode, OFlags, open};
use std::{fs::File, os::unix::fs::MetadataExt, path::PathBuf, sync::OnceLock};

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
