use anyhow::Context;
use std::path::PathBuf;

#[cfg(target_os = "macos")]
pub(super) fn data_dir() -> anyhow::Result<PathBuf> {
    Ok(std::env::home_dir()
        .filter(|home| home.is_absolute())
        .context("Missing home folder")?
        .join("Library/Application Support"))
}

#[cfg(target_os = "linux")]
pub(super) fn data_dir() -> anyhow::Result<PathBuf> {
    ["XDG_DATA_HOME", "HOME"]
        .into_iter()
        .find_map(|var| {
            let path = PathBuf::from(std::env::var_os(var)?);
            if !path.is_absolute() {
                return None;
            }
            Some(if var == "HOME" {
                path.join(".local/share")
            } else {
                path
            })
        })
        .context("Set XDG_DATA_HOME or HOME to an absolute path")
}
