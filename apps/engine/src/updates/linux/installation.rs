pub use crate::updates::unix::{clean_staging, lock};
use anyhow::{Result, ensure};
use clipp_protocol::installation::Package;
use std::{os::unix::fs::MetadataExt, path::PathBuf};

pub struct Installation {
    pub dir: PathBuf,
    pub package: Package,
}

pub fn running() -> Result<Installation> {
    ensure!(
        clipp_protocol::scope()? == "app",
        "Updates are disabled in test scopes"
    );
    let package = Package::running()?;
    let dir = package.location();
    let meta = dir.symlink_metadata()?;
    crate::updates::unix::check_identity(&meta)?;
    if matches!(package, Package::AppImage(_)) {
        ensure!(
            meta.uid() == rustix::process::geteuid().as_raw(),
            "Updates require an AppImage owned by your account"
        );
    }
    Ok(Installation { dir, package })
}
