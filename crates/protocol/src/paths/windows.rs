use std::path::{Component, Path, PathBuf, Prefix};

pub fn local_path(path: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    path.is_absolute() && matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
}

pub fn executable_path(path: &Path) -> bool {
    local_path(path)
        && !path.components().any(|c| c == Component::ParentDir)
        && path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("exe"))
}

pub fn executable_key(path: &Path) -> String {
    normalized_path(path).to_string_lossy().to_lowercase()
}

pub fn normalized_path(path: &Path) -> PathBuf {
    let mut key = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::VerbatimDisk(letter) | Prefix::Disk(letter) => {
                    key.push(format!("{}:", letter as char))
                }
                _ => key.push(prefix.as_os_str()),
            },
            Component::ParentDir
                if matches!(key.components().next_back(), Some(Component::Normal(_))) =>
            {
                key.pop();
            }
            Component::ParentDir if !key.has_root() => key.push(".."),
            Component::ParentDir | Component::CurDir => {}
            Component::RootDir => key.push(r"\"),
            Component::Normal(part) => key.push(part),
        }
    }
    key
}

#[test]
fn game_paths_match_local_drive_aliases_and_exclude_shares() {
    let path = Path::new(r"C:\Games\Pilot.EXE");
    assert!(executable_path(path));
    assert_eq!(
        executable_key(path),
        executable_key(Path::new(r"\\?\c:\games\pilot.exe"))
    );
    assert!(!local_path(Path::new(r"\\server\games\pilot.exe")));
    assert!(!executable_path(Path::new(r"C:\games\..\pilot.exe")));
    assert!(!executable_path(Path::new(r"C:\games\pilot.bat")));
}
