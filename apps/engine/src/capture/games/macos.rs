//! Match only the main executable of a game bundle. File names alone
//! cannot distinguish an application, a helper and a nested launcher.
use super::{StoreId, read_small, steam, title_key};
use anyhow::{Result, ensure};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    fs,
    path::Path,
};

unsafe extern "C" {
    fn clipp_game_metadata(
        bytes: *const c_void,
        count: usize,
        executable: *const c_char,
        title: *mut c_char,
        capacity: usize,
    ) -> i32;
    fn clipp_game_icon(path: *const c_char, output: *const c_char) -> bool;
}

pub(super) fn bundle(exe: &Path) -> Option<&Path> {
    let dir = exe.parent()?;
    let app = dir.parent()?.parent()?;
    (dir.ends_with("Contents/MacOS") && app.extension()? == "app").then_some(app)
}

fn metadata(exe: &Path) -> Option<(bool, String)> {
    let app = bundle(exe)?;
    let plist = read_small(&app.join("Contents/Info.plist"), 1024 * 1024)?;
    let file = CString::new(exe.file_name()?.to_str()?).ok()?;
    let mut name = [0; 257];
    // All buffers remain alive for the synchronous plist read. The native
    // side returns zero for a malformed bundle or a different executable.
    let kind = unsafe {
        clipp_game_metadata(
            plist.as_ptr().cast(),
            plist.len(),
            file.as_ptr(),
            name.as_mut_ptr(),
            name.len(),
        )
    };
    if kind == 0 {
        return None;
    }
    let title = unsafe { CStr::from_ptr(name.as_ptr()) }.to_str().ok()?;
    let title = if title.trim().is_empty() {
        app.file_stem()?.to_str()?
    } else {
        title
    };
    Some((kind == 2, title.to_owned()))
}

pub(super) fn installed_bundle(app: &Path, exe: &Path) -> Option<(String, Option<StoreId>)> {
    let (game, title) = metadata(exe)?;
    let game = game || engine_resources(app, exe);
    for folder in app.ancestors().take(6) {
        if let Some(common) = folder.parent()
            && common.ends_with("steamapps/common")
        {
            return steam::game(common.parent()?, folder, exe, game, &title_key(&title))
                .map(|(name, id)| (name, Some(StoreId::Steam(id))));
        }
    }
    game.then_some((title, None))
}

fn engine_resources(app: &Path, exe: &Path) -> bool {
    let contents = app.join("Contents");
    let resources = contents.join("Resources");
    let unity = contents.join("Frameworks/UnityPlayer.dylib").is_file()
        && resources.join("Data/globalgamemanagers").is_file();
    let unreal = resources.join("UE/Engine/Content/Paks").is_dir();
    let godot = resources
        .join(exe.file_name().unwrap_or_default())
        .with_extension("pck");
    let godot = std::fs::File::open(godot).is_ok_and(|mut file| {
        use std::io::Read;
        let mut signature = [0; 4];
        file.read_exact(&mut signature).is_ok() && signature == *b"GDPC"
    });
    unity || unreal || godot
}

pub(super) fn cache(root: &Path, name: &str, exe: &Path) -> Result<()> {
    let Some(app) = bundle(exe) else {
        return Ok(());
    };
    let target = clipp_protocol::artwork_path(root, name);
    if target.is_file() {
        return Ok(());
    }
    let dir = target.parent().unwrap();
    fs::create_dir_all(dir)?;
    let file = tempfile::NamedTempFile::new_in(dir)?;
    let app = CString::new(app.as_os_str().as_encoded_bytes())?;
    let output = CString::new(file.path().as_os_str().as_encoded_bytes())?;
    ensure!(
        unsafe { clipp_game_icon(app.as_ptr(), output.as_ptr()) },
        "Could not read the app icon"
    );
    file.persist_noclobber(target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bundle_metadata_only_identifies_the_game_executable() {
        let temp = tempfile::tempdir().unwrap();
        let contents = temp.path().join("Flight.app/Contents");
        fs::create_dir_all(contents.join("MacOS")).unwrap();
        let exe = contents.join("MacOS/Pilot");
        let plist = contents.join("Info.plist");
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <plist version="1.0"><dict>
        <key>CFBundleExecutable</key><string>Pilot</string>
        <key>CFBundleDisplayName</key><string>Sky Pilot</string>
        <key>LSApplicationCategoryType</key><string>public.app-category.action-games</string>
        </dict></plist>"#;
        fs::write(&plist, xml).unwrap();
        assert_eq!(
            super::super::installed_title(&exe),
            Some(("Sky Pilot".into(), None))
        );
        assert!(super::super::installed_title(&contents.join("MacOS/CrashReporter")).is_none());
        fs::write(&plist, xml.replace("action-games", "utilities")).unwrap();
        fs::write(
            temp.path().join("goggame-1.info"),
            br#"{"name":"Pilot","playTasks":[{"isPrimary":true,"path":"Another.exe"}]}"#,
        )
        .unwrap();
        assert!(super::super::installed_title(&exe).is_none());
        assert!(metadata(&exe).is_some());
        fs::write(&plist, b"broken").unwrap();
        assert!(metadata(&exe).is_none());
    }

    #[test]
    fn steam_bundle_paths_are_exact() {
        use super::super::steam::matches_launch_path;
        let exe = Path::new("folder/Flight.app/Contents/MacOS/Pilot");
        assert!(matches_launch_path("folder/Flight.app", exe));
        assert!(matches_launch_path(
            "folder/Flight.app/Contents/MacOS/Pilot",
            exe
        ));
        assert!(!matches_launch_path("Flight.app", exe));
        assert!(!matches_launch_path("folder/Other.app", exe));
        assert!(bundle(Path::new("Flight.app/Contents/Helpers/Pilot")).is_none());
    }
}
