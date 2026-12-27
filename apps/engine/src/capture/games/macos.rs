//! Match only the main executable of a game bundle. File names alone
//! cannot distinguish an application, a helper and a nested launcher.
use super::{StoreId, read_small, steam, title_key};
use anyhow::{Result, ensure};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    fs,
    path::{Path, PathBuf},
};

pub(super) fn steam_home() -> Option<PathBuf> {
    Some(std::env::home_dir()?.join("Library/Application Support/Steam"))
}

pub(super) fn matches_launch_path(launch: &str, exe: &Path) -> bool {
    // Steam may launch the bundle or its executable. Metadata checks
    // CFBundleExecutable before accepting the process as the game.
    bundle(exe).is_some_and(|app| steam::matches_path(launch, app))
        || steam::matches_path(launch, exe)
}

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

fn bundle(exe: &Path) -> Option<&Path> {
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

pub(super) fn installed_title(exe: &Path) -> Option<(String, Option<StoreId>)> {
    // Never use similarly named files in a shared ancestor such as
    // /Applications to identify a bundle with missing or invalid metadata.
    let Some(app) = bundle(exe) else {
        return super::installed_executable(exe);
    };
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

pub(super) fn cache_icon(root: &Path, name: &str, exe: &Path) -> Result<()> {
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
    fn steam_identity_requires_a_game_and_its_matching_bundle() {
        let root = tempfile::tempdir().unwrap();
        let apps = root.path().join("steamapps");
        let install = apps.join("common/Flight");
        let exe = install.join("Play.app/Contents/MacOS/Pilot");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(
            install.join("Play.app/Contents/Info.plist"),
            r#"<plist version="1.0"><dict><key>CFBundleExecutable</key>
            <string>Pilot</string></dict></plist>"#,
        )
        .unwrap();
        fs::write(
            apps.join("appmanifest_876.acf"),
            "\"installdir\" \"Flight\"\n\"name\" \"Sky Pilot\"",
        )
        .unwrap();
        let cache = root.path().join("appcache");
        fs::create_dir(&cache).unwrap();
        let install_cache = |kind: &str, launch: &str| {
            let body = format!(
                "\0appinfo\0\0common\0\x01type\0{kind}\0\x08\0config\0\0launch\0\x000\0\x01executable\0{launch}\0\x08\x08\x08\x08\x08"
            );
            let mut vdf = Vec::new();
            for word in [0x07564428, 1, 876, 60 + body.len() as u32] {
                vdf.extend(word.to_le_bytes());
            }
            vdf.extend([0; 60]);
            vdf.extend(body.as_bytes());
            fs::write(cache.join("appinfo.vdf"), vdf).unwrap();
        };
        install_cache("Game", "./Play.app");
        assert_eq!(
            super::super::installed_title(&exe),
            Some(("Sky Pilot".into(), Some(StoreId::Steam(876))))
        );
        assert!(super::super::installed_title(&exe.with_file_name("Updater")).is_none());
        install_cache("Game", "Other.app");
        assert!(super::super::installed_title(&exe).is_none());
        install_cache("Application", "./Play.app");
        assert!(super::super::installed_title(&exe).is_none());
    }

    #[test]
    fn steam_bundle_paths_are_exact() {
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
