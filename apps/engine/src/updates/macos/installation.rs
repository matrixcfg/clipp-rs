pub use crate::updates::unix::{clean_staging, lock};
use anyhow::{Context, Result, ensure};
use rustix::fs::{Access, access};
use std::{os::unix::fs::MetadataExt, path::PathBuf};

pub struct Installation {
    pub dir: PathBuf,
}

pub fn running() -> Result<Installation> {
    ensure!(
        clipp_protocol::scope()? == "app",
        "Updates are disabled in test scopes"
    );
    let dir = clipp_protocol::installed_directory()?;
    let meta = dir.symlink_metadata()?;
    crate::updates::unix::check_identity(&meta)?;
    let parent = dir.parent().context("Missing application directory")?;
    ensure!(
        meta.is_dir()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && access(parent, Access::WRITE_OK | Access::EXEC_OK).is_ok(),
        "Copy clipp-rs to your Applications folder before updating"
    );
    Ok(Installation { dir })
}
