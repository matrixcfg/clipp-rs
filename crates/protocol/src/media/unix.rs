use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub fn media_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.stdin(Stdio::null());
    command
}

#[cfg(target_os = "linux")]
pub fn media_dir() -> anyhow::Result<PathBuf> {
    let paths = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&paths)
        .find(|p| p.is_absolute() && p.join("ffmpeg").is_file() && p.join("ffprobe").is_file())
        .ok_or_else(|| anyhow::anyhow!("Install FFmpeg and ffprobe to use the recorder"))
}

#[cfg(target_os = "macos")]
pub fn media_dir() -> anyhow::Result<PathBuf> {
    crate::installation::media_dir(&std::env::current_exe()?)
}
