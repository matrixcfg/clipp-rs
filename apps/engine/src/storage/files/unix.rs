use anyhow::Context;
use std::{
    fs::{self, File},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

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

pub(in crate::storage) fn open_import_source(path: &Path) -> io::Result<File> {
    File::open(path)
}

pub(in crate::storage) fn delete_managed(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(crate) fn publish_new(source: &Path, target: &Path) -> io::Result<()> {
    // A rename could replace an existing clip. Link first to claim the name.
    fs::hard_link(source, target)?;
    let _ = fs::remove_file(source);
    Ok(())
}
