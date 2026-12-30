use anyhow::Context;
use std::path::PathBuf;

pub(super) fn data_dir() -> anyhow::Result<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .context("Missing LocalAppData")
}
