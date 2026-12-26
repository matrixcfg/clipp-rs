pub(super) mod audio;
pub(super) mod encoding;
mod process;

use anyhow::Result;
pub(super) use process::Encoder;
use std::path::Path;

pub(super) fn source_failure(message: &str) -> bool {
    message.starts_with("Capture input:") || message.contains("Error opening input")
}

pub(crate) fn available_space(dir: &Path) -> Result<u64> {
    let stats = rustix::fs::statvfs(dir)?;
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}
