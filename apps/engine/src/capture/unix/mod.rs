pub(super) mod audio;
pub(super) mod encoding;
mod process;
pub(super) mod writer;

use anyhow::Result;
pub(super) use process::Encoder;
#[cfg(test)]
pub(super) use process::spawn_ffmpeg;
use std::path::Path;

// Keep encoder failures distinct from device errors until the retry decision.
// Both can close the same FFmpeg inputs during initialization.
#[derive(Debug)]
pub(super) struct EncoderFailure;

impl std::fmt::Display for EncoderFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Video encoder failed")
    }
}

pub(super) fn source_failure(message: &str) -> bool {
    message.starts_with("Capture input:") || message.contains("Error opening input")
}

pub(crate) fn available_space(dir: &Path) -> Result<u64> {
    let stats = rustix::fs::statvfs(dir)?;
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}
