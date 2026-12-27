use std::path::{Component, Path, PathBuf};

pub fn local_path(path: &Path) -> bool {
    path.is_absolute()
}

pub fn executable_path(path: &Path) -> bool {
    local_path(path) && !path.components().any(|c| c == Component::ParentDir)
}

pub fn executable_key(path: &Path) -> String {
    normalized_path(path).to_string_lossy().into_owned()
}

pub fn normalized_path(path: &Path) -> PathBuf {
    path.components().collect()
}

#[test]
fn unix_presets_keep_case_and_reject_relative_paths() {
    assert_ne!(
        executable_key(Path::new("/Games/A")),
        executable_key(Path::new("/games/a"))
    );
    assert!(!executable_path(Path::new("games/A")));
    assert!(!executable_path(Path::new("/games/../A")));
}
