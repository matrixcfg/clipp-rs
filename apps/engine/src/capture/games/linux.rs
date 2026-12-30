//! Native and Proton game installations use the same local Steam cache.
use super::steam;
use std::path::{Path, PathBuf};

pub(super) fn steam_home() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    [
        ".local/share/Steam",
        ".steam/steam",
        ".var/app/com.valvesoftware.Steam/data/Steam",
    ]
    .into_iter()
    .map(|dir| home.join(dir))
    .find(|root| root.is_absolute() && root.join("appcache/appinfo.vdf").is_file())
}

pub(super) fn matches_launch_path(launch: &str, exe: &Path) -> bool {
    // Proton launch entries use Windows separators. The window owner has
    // already been resolved to a case-sensitive local path.
    if launch.contains('\\')
        && exe
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("exe"))
    {
        return steam::matches_path(&launch.replace('\\', "/"), exe);
    }
    steam::matches_path(launch, exe)
}
