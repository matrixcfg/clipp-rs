use super::{
    Library, checked,
    files::{
        LinkState, VerifiedMedia, delete_managed, media_exists, unique_suffix, valid_media_name,
    },
    ingest::epoch_millis,
};
use clipp_protocol::Clip;
use std::{
    cell::OnceCell,
    collections::HashMap,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::SystemTime,
};

pub(crate) fn stage(root: &Path) -> PathBuf {
    root.join("media")
        .join(format!("Screenshot-{}.part2", unique_suffix()))
}

#[cfg(windows)]
fn no_staged_screenshots(media: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, GetLastError, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW},
    };

    // Include both .tmp variants. Any match or unexpected error needs the full scan.
    for pattern in ["Screenshot-*.part*", "Screenshot-*.capture*"] {
        let query: Vec<u16> = media
            .join(pattern)
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        let mut data = WIN32_FIND_DATAW::default();
        // SAFETY: The query is NUL-terminated and data is writable for the call.
        // Close each successful search exactly once without using the matched path.
        unsafe {
            let handle = FindFirstFileW(query.as_ptr(), &mut data);
            if handle != INVALID_HANDLE_VALUE {
                FindClose(handle);
                return false;
            }
            if GetLastError() != ERROR_FILE_NOT_FOUND {
                return false;
            }
        }
    }
    true
}

pub(super) type Stages = OnceCell<Result<HashMap<String, Vec<PathBuf>>, String>>;

// The ordinary path needs a single lazy stage scan. If the directory keeps
// changing, take one refresh and one last scan shared by the remaining IDs.
#[derive(Default)]
pub(super) struct PurgeBatch<'a> {
    ids: &'a [String],
    pub(super) initial: Stages,
    refresh: Stages,
    last: Stages,
    before_last: OnceCell<HashMap<&'a str, Option<LinkState>>>,
}

impl<'a> PurgeBatch<'a> {
    pub(super) fn new(ids: &'a [String]) -> Self {
        Self {
            ids,
            ..Self::default()
        }
    }

    fn snapshot(&self, media: &Path) -> &HashMap<&'a str, Option<LinkState>> {
        self.before_last.get_or_init(|| {
            self.ids
                .iter()
                .filter_map(|id| {
                    let name = format!("{id}.png");
                    if !valid_media_name(id, &name) {
                        return None;
                    }
                    // An unreadable entry has no evidence of stability. Never
                    // treat that error as a successful observation of absence.
                    let state = VerifiedMedia::snapshot(&media.join(name)).ok()?;
                    Some((id.as_str(), state))
                })
                .collect()
        })
    }
}

fn scan_stages(media: &Path) -> Result<HashMap<String, Vec<PathBuf>>, String> {
    let mut stages = HashMap::<String, Vec<PathBuf>>::new();
    #[cfg(windows)]
    if no_staged_screenshots(media) {
        return Ok(stages);
    }
    for entry in checked(fs::read_dir(media))? {
        let entry = checked(entry)?;
        if let Some((stem, ext)) = entry.file_name().to_str().and_then(|s| s.rsplit_once('.'))
            && (ext.eq_ignore_ascii_case("part") || ext.eq_ignore_ascii_case("part2"))
        {
            stages
                .entry(stem.to_ascii_lowercase())
                .or_default()
                .push(entry.path());
        }
    }
    Ok(stages)
}

impl Library {
    pub(super) fn screenshot_stages(
        &self,
        media: &Path,
        id: &str,
        cache: &Stages,
    ) -> Result<Vec<PathBuf>, String> {
        let stages = cache
            .get_or_init(|| scan_stages(media))
            .as_ref()
            .map_err(Clone::clone)?;
        let Some(paths) = stages.get(&id.to_ascii_lowercase()) else {
            return Ok(Vec::new());
        };
        if self.stage_owners(id)? != 1 {
            return Err("Ambiguous screenshot stage ownership".into());
        }
        Ok(paths.clone())
    }

    pub(super) fn purge_screenshot_stages(
        &self,
        media: &Path,
        id: &str,
        bytes: u64,
        output: Option<&VerifiedMedia>,
        batch: &PurgeBatch<'_>,
    ) -> Result<Vec<PathBuf>, String> {
        let cache = if batch.last.get().is_some() {
            &batch.last
        } else if batch.refresh.get().is_some() {
            &batch.refresh
        } else {
            &batch.initial
        };
        let cached = cache.get().is_some();
        let paths = self.screenshot_stages(media, id, cache)?;
        if !cached {
            return Ok(paths);
        }
        // A previous victim's scan cannot rule out a new direct stage. A
        // new hard link can also have different casing on a sensitive volume.
        let mut changed = false;
        for ext in ["part", "part2"] {
            let path = media.join(format!("{id}.{ext}"));
            let seen = paths.iter().any(|entry| {
                entry
                    .extension()
                    .is_some_and(|s| s.eq_ignore_ascii_case(std::ffi::OsStr::new(ext)))
            });
            if !seen && checked(media_exists(&path, bytes))? {
                changed = true;
            }
        }
        let state = checked(output.map(VerifiedMedia::links).transpose())?;
        if !changed
            && state
                .as_ref()
                .is_some_and(|s| s.count <= paths.len() as u64 + 1)
        {
            return Ok(paths);
        }
        if batch.refresh.get().is_none() {
            return self.screenshot_stages(media, id, &batch.refresh);
        }
        // Keep the verified PNG in place until the final scan can identify
        // every alias. Stable links outside the library are harmless. A later
        // change must leave the PNG and deletion intent together for retry.
        let before = batch.snapshot(media);
        if batch.last.get().is_none() {
            return self.screenshot_stages(media, id, &batch.last);
        }
        if changed || before.get(id) != Some(&state) {
            return Err("Screenshot links changed during deletion. Retry the library scan.".into());
        }
        Ok(paths)
    }

    pub(crate) fn save_screenshot(
        &self,
        staging: &Path,
        game: Option<String>,
    ) -> Result<(), String> {
        let (clip, output) = self.journal_screenshot(staging, game)?;
        self.publish(&clip, staging, &output)
    }

    fn journal_screenshot(
        &self,
        staging: &Path,
        game: Option<String>,
    ) -> Result<(Clip, VerifiedMedia), String> {
        let id = staging
            .file_stem()
            .and_then(|id| id.to_str())
            .ok_or("Invalid screenshot filename")?;
        let filename = format!("{id}.png");
        if !valid_media_name(id, &filename) {
            return Err("Invalid screenshot filename".into());
        }
        let mut file = checked(File::options().read(true).write(true).open(staging))?;
        let metadata = checked(file.metadata())?;
        let mut signature = [0; 8];
        let mut end_chunk = [0; 12];
        if file.read_exact(&mut signature).is_err()
            || signature != *b"\x89PNG\r\n\x1a\n"
            || file.seek(SeekFrom::End(-12)).is_err()
            || file.read_exact(&mut end_chunk).is_err()
            || end_chunk != *b"\0\0\0\0IEND\xae\x42\x60\x82"
        {
            return Err("No complete screenshot PNG was captured".into());
        }
        checked(file.sync_all())?;
        drop(file);
        let clip = Clip {
            favorite: false,
            id: id.into(),
            title: "Screenshot".into(),
            path: staging.with_extension("png"),
            thumbnail: None,
            kind: "screenshot".into(),
            duration_ms: 0,
            created_ms: epoch_millis(metadata.created().unwrap_or_else(|_| SystemTime::now())),
            bytes: metadata.len(),
            trashed: false,
            bookmarks_ms: Vec::new(),
            game,
            game_icon: None,
        };
        let output = self.journal(&clip, &filename, staging, None)?;
        Ok((clip, output))
    }

    pub(super) fn recover_screenshot_staging(&self) -> Result<(), String> {
        // Only startup scans before any capture worker can write a new stage.
        let media = self.managed_dir("media")?;
        #[cfg(windows)]
        if no_staged_screenshots(&media) {
            return Ok(());
        }
        for entry in checked(fs::read_dir(media))? {
            let entry = checked(entry)?;
            let name = entry.file_name();
            if checked(entry.file_type())?.is_file()
                && let Some(name) = name.to_str()
                && let Some(id) = name
                    .strip_suffix(".part2")
                    .or_else(|| name.strip_suffix(".part2.tmp"))
                    .or_else(|| name.strip_suffix(".part.tmp"))
                    .or_else(|| name.strip_suffix(".capture"))
                    .or_else(|| name.strip_suffix(".capture.tmp"))
                && id.starts_with("Screenshot-")
                && valid_media_name(id, &format!("{id}.png"))
            {
                let result = if !name.ends_with(".part2") {
                    checked(delete_managed(&entry.path()))
                } else if self.stage_owners(id)? == 0 {
                    // Legacy .part files without a row could also be aliases
                    // left by an old purge. Only new captures use .part2.
                    self.journal_screenshot(&entry.path(), None).map(|_| ())
                } else {
                    Ok(())
                };
                if let Err(error) = result {
                    eprintln!("Could not recover staged screenshot {id}: {error}");
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_process::{invoke, media_command};
    use std::time::Duration;

    #[cfg(windows)]
    #[test]
    fn staging_probe_requires_a_definite_miss_for_every_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("映像".repeat(70)).join("é".repeat(120));
        fs::create_dir_all(&media).unwrap();
        let media = fs::canonicalize(media).unwrap();
        fs::write(media.join("Screenshot-a.png"), b"published").unwrap();
        fs::write(media.join("Clip-b.part"), b"video").unwrap();
        assert!(no_staged_screenshots(&media));
        assert!(!no_staged_screenshots(&media.join("missing")));

        for suffix in [
            ".part",
            ".part2",
            ".part2.tmp",
            ".part.tmp",
            ".capture",
            ".capture.tmp",
        ] {
            let path = media.join(format!("Screenshot-1a-f-0{suffix}"));
            fs::write(&path, b"staged").unwrap();
            assert!(!no_staged_screenshots(&media), "{suffix}");
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn startup_only_removes_managed_screenshot_temps() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("media");
        fs::create_dir(&media).unwrap();
        let folder = media.join("Screenshot-1.capture");
        let foreign = media.join("Screenshot-unmanaged.part.tmp");
        let partial = media.join("Screenshot-2.capture.tmp");
        fs::create_dir(&folder).unwrap();
        fs::write(&foreign, b"keep").unwrap();
        fs::write(&partial, b"unverified").unwrap();

        let library = Library::open(dir.path().into(), PathBuf::new(), PathBuf::new()).unwrap();
        assert!(!partial.exists());
        assert!(!library.has_clip("Screenshot-2").unwrap());
        assert!(folder.is_dir());
        assert_eq!(fs::read(foreign).unwrap(), b"keep");
    }

    #[test]
    fn screenshot_lifecycle_preserves_recordings_and_original_bytes() {
        let media = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/media");
        let ffmpeg = media.join("ffmpeg.exe");
        if !ffmpeg.is_file() {
            eprintln!("Screenshot lifecycle test requires target/media/ffmpeg.exe");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let open =
            || Library::open(root.to_owned(), ffmpeg.clone(), media.join("ffprobe.exe")).unwrap();
        let library = open();
        let video = root.join("media/Clip-a.mp4");
        fs::write(&video, b"existing replay").unwrap();
        library
            .db
            .execute(
                "INSERT INTO clips (id,title,filename,kind,duration_ms,created_ms,bytes,ready)
             VALUES ('Clip-a','Replay clip','Clip-a.mp4','clip',1000,1,15,1)",
                [],
            )
            .unwrap();
        let staging = stage(root);
        invoke(
            media_command(&ffmpeg)
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=s=641x359",
                    "-frames:v",
                    "1",
                    "-threads",
                    "1",
                    "-c:v",
                    "png",
                    "-f",
                    "image2",
                    "-update",
                    "1",
                ])
                .arg(&staging),
            "FFmpeg",
            Duration::from_secs(5),
        )
        .unwrap();
        let original = fs::read(&staging).unwrap();
        library
            .save_screenshot(&staging, Some("Test Game".into()))
            .unwrap();
        let browse = |library: &Library, trashed, kind, game: &str| {
            let games = if game.is_empty() {
                vec![]
            } else {
                vec![game.to_owned()]
            };
            library
                .browse(trashed, 0, 24, "", (kind, &games), (false, false))
                .unwrap()
        };
        assert_eq!(browse(&library, false, "", "").clips[0].id, "Clip-a");
        let screenshot = browse(&library, false, "screenshot", "Test Game")
            .clips
            .remove(0);
        assert!(
            screenshot
                .thumbnail
                .as_ref()
                .is_some_and(|path| path.is_file())
        );
        assert_eq!(&original[16..24], &[0, 0, 2, 129, 0, 0, 1, 103]);
        let export = root.join("original.png");
        library.export(&screenshot.id, &export).unwrap();
        assert_eq!(fs::read(&export).unwrap(), original);
        assert!(library.export(&screenshot.id, &export).is_err());
        assert!(
            library
                .export(&screenshot.id, &root.join("wrong.mp4"))
                .is_err()
        );
        library.trash(&screenshot.id).unwrap();
        assert_eq!(browse(&library, false, "screenshot", "").total, 0);
        assert_eq!(
            browse(&library, true, "all_media", "").clips[0].id,
            screenshot.id
        );
        drop(library);

        let library = open();
        library.recover().unwrap();
        library.restore(&screenshot.id).unwrap();
        assert_eq!(browse(&library, false, "screenshot", "").total, 1);
        assert!(library.purge(&screenshot.id).is_err());
        library.trash(&screenshot.id).unwrap();
        library.purge(&screenshot.id).unwrap();
        assert!(!screenshot.path.exists());
        assert!(!screenshot.thumbnail.unwrap().exists());
        assert_eq!(fs::read(export).unwrap(), original);
        assert_eq!(fs::read(video).unwrap(), b"existing replay");
        assert_eq!(library.list(false, 0, 10).unwrap().len(), 1);
        let unindexed = stage(root);
        let unverified = stage(root).with_extension("capture");
        let incomplete = unverified.with_added_extension("tmp");
        fs::write(&unverified, &original).unwrap();
        fs::write(&incomplete, &original).unwrap();
        let id = unindexed.file_stem().unwrap().to_str().unwrap();
        fs::write(&unindexed, &original).unwrap();
        assert!(library.detail(id).is_err());
        drop(library);

        let library = open();
        library.recover().unwrap();
        let recovered = library.detail(id).unwrap();
        assert!(!unverified.exists() && !incomplete.exists());
        assert!(
            library
                .detail(unverified.file_stem().unwrap().to_str().unwrap())
                .is_err()
        );
        assert_eq!(fs::read(recovered.path).unwrap(), original);
        assert!(recovered.thumbnail.unwrap().is_file());
        assert!(!unindexed.exists());
    }

    fn test_png() -> Vec<u8> {
        png_with_pixel(42)
    }

    fn png_with_pixel(pixel: u8) -> Vec<u8> {
        let mut png = Vec::new();
        png::Encoder::new(&mut png, 1, 1)
            .write_header()
            .unwrap()
            .write_image_data(&[pixel])
            .unwrap();
        png
    }

    // Replace the directory entry after hashing, while SQLite is waiting for
    // the catalog writer. Keep the original so the operation can be retried.
    fn replace_during_write(lib: &mut Library, path: &Path) {
        let writer = Library::open_catalog(lib.root.clone()).unwrap();
        writer.db.execute_batch("BEGIN IMMEDIATE").unwrap();
        let path = path.to_owned();
        let replacement = png_with_pixel(43);
        assert_eq!(fs::read(&path).unwrap().len(), replacement.len());
        lib.db
            .busy_handler(Some(move |attempt| {
                assert_eq!(attempt, 0);
                fs::rename(&path, path.with_added_extension("old")).unwrap();
                fs::write(&path, &replacement).unwrap();
                writer.db.execute_batch("COMMIT").unwrap();
                true
            }))
            .unwrap();
    }

    #[test]
    fn replaced_stage_stays_pending_across_a_busy_journal_write() {
        for legacy in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut lib = Library::open(dir.path().into(), PathBuf::new(), PathBuf::new()).unwrap();
            let path = dir.path().join("media/Screenshot-a.png");
            let stage = path.with_extension(if legacy { "part" } else { "part2" });
            fs::write(&stage, test_png()).unwrap();
            fs::write(lib.thumbnail_path("Screenshot-a"), b"jpg").unwrap();
            if legacy {
                lib.db.execute(
                    "INSERT INTO clips(id,title,filename,kind,duration_ms,created_ms,bytes,ready)
                     VALUES('Screenshot-a','Test','Screenshot-a.png','screenshot',0,1,?1,0)",
                    [test_png().len() as i64],
                ).unwrap();
            }
            replace_during_write(&mut lib, &stage);
            if legacy {
                lib.recover().unwrap();
            } else {
                assert!(lib.save_screenshot(&stage, None).is_err());
            }
            assert!(lib.has_clip("Screenshot-a").unwrap() && lib.detail("Screenshot-a").is_err());
            assert!(!path.exists());
            assert_eq!(fs::read(&stage).unwrap(), png_with_pixel(43));
            fs::remove_file(&stage).unwrap();
            fs::rename(stage.with_added_extension("old"), &stage).unwrap();
            lib.recover().unwrap();
            assert!(lib.detail("Screenshot-a").is_ok());
            assert_eq!(fs::read(path).unwrap(), test_png());
        }
    }

    #[test]
    fn replaced_final_survives_a_busy_purge_or_readiness_write() {
        for purge in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut lib = Library::open(dir.path().into(), PathBuf::new(), PathBuf::new()).unwrap();
            let stage = dir.path().join("media/Screenshot-a.part2");
            let path = stage.with_extension("png");
            fs::write(&stage, test_png()).unwrap();
            fs::write(lib.thumbnail_path("Screenshot-a"), b"jpg").unwrap();
            if purge {
                lib.save_screenshot(&stage, None).unwrap();
                lib.trash("Screenshot-a").unwrap();
            } else {
                lib.journal_screenshot(&stage, None).unwrap();
                fs::hard_link(&stage, &path).unwrap();
            }
            replace_during_write(&mut lib, &path);
            if purge {
                assert!(lib.purge("Screenshot-a").is_err());
            } else {
                lib.recover().unwrap();
                assert!(lib.detail("Screenshot-a").is_err());
            }
            assert!(lib.has_clip("Screenshot-a").unwrap());
            assert_eq!(fs::read(&path).unwrap(), png_with_pixel(43));
            fs::remove_file(&path).unwrap();
            fs::rename(path.with_added_extension("old"), &path).unwrap();
            lib.recover().unwrap();
            assert_eq!(lib.has_clip("Screenshot-a").unwrap(), !purge);
            assert_eq!(path.exists(), !purge);
        }
    }

    #[test]
    fn unjournaled_legacy_screenshots_cannot_be_distinguished_from_purged_links() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Library::open(dir.path().into(), PathBuf::new(), PathBuf::new()).unwrap();
        let lib = open();
        let media = dir.path().join("media");
        let purged = media.join("Screenshot-a.part");
        let interrupted = media.join("Screenshot-b.part");
        let fresh = stage(dir.path());
        let png = test_png();
        fs::write(&purged, &png).unwrap();
        let final_name = purged.with_extension("png");
        fs::hard_link(&purged, &final_name).unwrap();
        fs::remove_file(&final_name).unwrap();
        fs::write(&interrupted, &png).unwrap();
        fs::write(&fresh, &png).unwrap();
        let fresh_id = fresh.file_stem().unwrap().to_str().unwrap();
        fs::write(lib.thumbnail_path(fresh_id), b"jpg").unwrap();
        drop(lib);
        for _ in 0..2 {
            let lib = open();
            lib.recover().unwrap();
            assert_eq!(fs::read(lib.detail(fresh_id).unwrap().path).unwrap(), png);
            for path in [&purged, &interrupted] {
                assert_eq!(fs::read(path).unwrap(), png);
                assert!(!path.with_extension("png").exists());
                assert!(
                    !lib.has_clip(path.file_stem().unwrap().to_str().unwrap())
                        .unwrap()
                );
            }
        }
    }

    #[test]
    fn same_size_replacements_remain_pending_before_and_after_the_move() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Library::open(dir.path().into(), PathBuf::new(), PathBuf::new()).unwrap();
        let lib = open();
        let staging = stage(dir.path());
        let png = test_png();
        fs::write(&staging, &png).unwrap();
        let (clip, _) = lib.journal_screenshot(&staging, None).unwrap();
        fs::write(lib.thumbnail_path(&clip.id), b"jpg").unwrap();
        drop(lib);
        let other = vec![0; png.len()];
        fs::write(&staging, &other).unwrap();
        for path in [&staging, &clip.path] {
            if path == &clip.path {
                fs::rename(&staging, path).unwrap();
            }
            let lib = open();
            lib.recover().unwrap();
            assert!(lib.has_clip(&clip.id).unwrap());
            assert!(lib.detail(&clip.id).is_err());
            assert_eq!(fs::read(path).unwrap(), other);
        }
        fs::write(&clip.path, png).unwrap();
        let lib = open();
        lib.recover().unwrap();
        assert!(lib.detail(&clip.id).is_ok());
    }

    #[test]
    fn interrupted_screenshot_links_do_not_survive_publication_or_purge() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Library::open(dir.path().into(), PathBuf::new(), PathBuf::new()).unwrap();
        let lib = open();
        let staging = stage(dir.path());
        let png = test_png();
        fs::write(&staging, &png).unwrap();
        let (clip, _) = lib.journal_screenshot(&staging, None).unwrap();
        fs::write(lib.thumbnail_path(&clip.id), b"jpg").unwrap();
        // The link succeeded but the process died before unlinking the stage.
        fs::hard_link(&staging, &clip.path).unwrap();
        drop(lib);

        let lib = open();
        #[cfg(windows)]
        {
            // Deny deletion on the first attempt to clean up the link.
            let lock = crate::storage::files::open_import_source(&staging).unwrap();
            lib.recover().unwrap();
            assert!(lib.has_clip(&clip.id).unwrap());
            assert!(lib.detail(&clip.id).is_err());
            assert!(staging.exists() && clip.path.exists());
            drop(lock);
        }
        lib.recover().unwrap();
        assert!(lib.detail(&clip.id).is_ok());
        assert!(!staging.exists());
        assert_eq!(fs::read(&clip.path).unwrap(), png);
        // Older versions could also leave this alias on an already ready row.
        fs::hard_link(&clip.path, &staging).unwrap();
        lib.trash(&clip.id).unwrap();
        lib.purge(&clip.id).unwrap();
        drop(lib);
        for _ in 0..2 {
            let lib = open();
            assert!(!lib.has_clip(&clip.id).unwrap());
            lib.recover().unwrap();
            assert!(!lib.has_clip(&clip.id).unwrap());
            assert!(!staging.exists() && !clip.path.exists());
        }
    }

    #[test]
    fn case_renamed_stages_cannot_revive_a_purged_screenshot() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Library::open(dir.path().into(), PathBuf::new(), PathBuf::new()).unwrap();
        let lib = open();
        let media = dir.path().join("media");
        let stage = media.join("Screenshot-a.part2");
        let alias = media.join("Screenshot-A.part2");
        let png = test_png();
        fs::write(&stage, &png).unwrap();
        let (clip, _) = lib.journal_screenshot(&stage, None).unwrap();
        fs::write(lib.thumbnail_path(&clip.id), b"jpg").unwrap();
        fs::write(&clip.path, &png).unwrap();
        fs::rename(&stage, media.join("moving")).unwrap();
        fs::rename(media.join("moving"), &alias).unwrap();
        drop(lib);

        let lib = open();
        lib.recover().unwrap();
        assert!(lib.has_clip(&clip.id).unwrap() && lib.detail(&clip.id).is_err());
        assert_eq!(fs::read(&alias).unwrap(), png);
        assert_eq!(fs::read(&clip.path).unwrap(), png);
        fs::remove_file(&clip.path).unwrap();
        fs::hard_link(&alias, &clip.path).unwrap();
        lib.recover().unwrap();
        assert!(lib.detail(&clip.id).is_ok());
        assert!(!alias.exists());
        // Even identical bytes do not prove this is a link to the final file.
        fs::write(&alias, &png).unwrap();
        lib.trash(&clip.id).unwrap();
        assert!(lib.purge(&clip.id).is_err());
        assert_eq!(fs::read(&alias).unwrap(), png);
        assert_eq!(fs::read(&clip.path).unwrap(), png);
        fs::remove_file(&alias).unwrap();
        fs::hard_link(&clip.path, &alias).unwrap();
        drop(lib);

        for _ in 0..2 {
            let lib = open();
            lib.recover().unwrap();
            assert!(!lib.has_clip(&clip.id).unwrap());
            assert!(!lib.has_clip("Screenshot-A").unwrap());
            assert!(!alias.exists() && !clip.path.exists());
        }
    }

    fn screenshot_batch(lib: &Library, count: usize) -> Vec<String> {
        let ids: Vec<_> = (10..10 + count)
            .map(|i| format!("Screenshot-{i:x}"))
            .collect();
        for id in &ids {
            let stage = lib.root.join("media").join(format!("{id}.part2"));
            fs::write(&stage, test_png()).unwrap();
            fs::write(lib.thumbnail_path(id), b"jpg").unwrap();
            lib.save_screenshot(&stage, None).unwrap();
            lib.trash(id).unwrap();
        }
        ids
    }

    #[test]
    fn batch_purge_rechecks_links_created_after_the_first_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Library::open(dir.path().into(), PathBuf::new(), PathBuf::new()).unwrap();
        let lib = open();
        let media = dir.path().join("media");
        let ids = screenshot_batch(&lib, 3);
        let late = media.clone();
        lib.db
            .create_scalar_function(
                "late_links",
                0,
                rusqlite::functions::FunctionFlags::default(),
                move |_| {
                    assert!(!late.join("Screenshot-a.png").exists());
                    for (token, alias) in [("b", "b"), ("c", "C")] {
                        fs::hard_link(
                            late.join(format!("Screenshot-{token}.png")),
                            late.join(format!("Screenshot-{alias}.part2")),
                        )
                        .unwrap();
                    }
                    Ok(true)
                },
            )
            .unwrap();
        lib.db
            .execute_batch(
                "CREATE TEMP TRIGGER late AFTER DELETE ON clips WHEN OLD.id='Screenshot-a'
             BEGIN SELECT late_links(); END;",
            )
            .unwrap();
        lib.trash_batch(clipp_protocol::TrashAction::Delete(ids))
            .unwrap();
        drop(lib);
        for _ in 0..2 {
            let lib = open();
            lib.recover().unwrap();
            assert_eq!(fs::read_dir(&media).unwrap().count(), 0);
            assert!(lib.list(false, 0, 10).unwrap().is_empty());
        }
    }

    #[test]
    fn batch_purge_retains_ownership_of_a_renamed_final() {
        for rename_after in ["Screenshot-a", "Screenshot-b"] {
            let dir = tempfile::tempdir().unwrap();
            let open = || Library::open(dir.path().into(), PathBuf::new(), PathBuf::new()).unwrap();
            let lib = open();
            let ids = screenshot_batch(&lib, 3);
            let media = dir.path().join("media");
            let alias = media.join("Screenshot-C.part2");
            let late = media.clone();
            lib.db
                .create_scalar_function(
                    "rename_final",
                    1,
                    rusqlite::functions::FunctionFlags::default(),
                    move |ctx| {
                        let id = ctx.get::<String>(0)?;
                        if id == rename_after {
                            fs::rename(
                                late.join("Screenshot-c.png"),
                                late.join("Screenshot-C.part2"),
                            )
                            .unwrap();
                        } else if id == "Screenshot-a" {
                            // Force the shared refresh before the later rename.
                            fs::hard_link(
                                late.join("Screenshot-b.png"),
                                late.join("Screenshot-b.part2"),
                            )
                            .unwrap();
                        }
                        Ok(true)
                    },
                )
                .unwrap();
            lib.db.execute_batch(
                "CREATE TEMP TRIGGER late AFTER DELETE ON clips BEGIN SELECT rename_final(OLD.id); END;"
            ).unwrap();
            let result = lib.trash_batch(clipp_protocol::TrashAction::Delete(ids));
            drop(lib);
            for _ in 0..2 {
                let lib = open();
                lib.recover().unwrap();
                assert!(lib.list(false, 0, 10).unwrap().is_empty());
                assert!(lib.has_clip("Screenshot-c").unwrap());
                assert_eq!(fs::read(&alias).unwrap(), test_png());
                assert_eq!(fs::read_dir(&media).unwrap().count(), 1);
            }
            assert!(result.unwrap_err().starts_with("1 of 3 failed"));
            // Restoring the managed name lets the durable deletion finish.
            fs::rename(&alias, media.join("Screenshot-c.png")).unwrap();
            let lib = open();
            lib.recover().unwrap();
            assert!(!lib.has_clip("Screenshot-c").unwrap());
            assert_eq!(fs::read_dir(&media).unwrap().count(), 0);
        }
    }

    #[test]
    fn late_alias_after_refresh_is_verified_before_budget_credit() {
        for interrupt in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let open = || {
                Library::open(dir.path().join("library"), PathBuf::new(), PathBuf::new()).unwrap()
            };
            let lib = open();
            screenshot_batch(&lib, 3);
            let media = lib.root.join("media");
            let backup = dir.path().join("backup.png");
            fs::hard_link(media.join("Screenshot-b.png"), &backup).unwrap();
            let other = media.join("Clip-d.mp4");
            fs::write(&other, b"saved").unwrap();
            let alias = media.join("Screenshot-C.part2");
            let late = media.clone();
            lib.db
                .create_scalar_function(
                    "late_alias",
                    0,
                    rusqlite::functions::FunctionFlags::default(),
                    move |_| {
                        fs::hard_link(
                            late.join("Screenshot-c.png"),
                            late.join("Screenshot-C.part2"),
                        )
                        .unwrap();
                        Ok(true)
                    },
                )
                .unwrap();
            lib.db
                .execute_batch(
                    "UPDATE clips SET created_ms=0;
                 INSERT INTO clips(id,title,filename,kind,duration_ms,created_ms,bytes,ready)
                 VALUES('Clip-d','Other','Clip-d.mp4','clip',1,1,5,1),
                       ('Clip-e','Latest','Clip-e.mp4','clip',1,2,(1<<30)-5,1);
                 CREATE TEMP TRIGGER late AFTER DELETE ON clips WHEN OLD.id='Screenshot-b'
                 BEGIN SELECT late_alias(); END;",
                )
                .unwrap();
            if interrupt {
                // There is still pressure to evict the unrelated recording.
                lib.db
                    .execute_batch(
                        "UPDATE clips SET bytes=1<<30 WHERE id='Clip-e';
                     CREATE TEMP TRIGGER stop BEFORE DELETE ON clips WHEN OLD.id='Screenshot-c'
                     BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
                    )
                    .unwrap();
                assert!(lib.enforce_budget(1, "Clip-e").is_err());
                assert!(lib.has_clip("Screenshot-c").unwrap());
                assert_eq!(fs::read(&other).unwrap(), b"saved");
                lib.db
                    .execute("UPDATE clips SET bytes=(1<<30)-5 WHERE id='Clip-e'", [])
                    .unwrap();
            } else {
                assert_eq!(lib.enforce_budget(1, "Clip-e").unwrap(), 1 << 30);
            }
            drop(lib);
            for _ in 0..2 {
                let lib = open();
                assert_eq!(lib.enforce_budget(1, "Clip-e").unwrap(), 1 << 30);
                lib.recover().unwrap();
                assert_eq!(lib.used_bytes().unwrap(), 1 << 30);
                assert!(!lib.has_clip("Screenshot-c").unwrap());
                assert!(!alias.exists() && !media.join("Screenshot-c.png").exists());
                assert_eq!(fs::read(&backup).unwrap(), test_png());
                assert_eq!(fs::read(&other).unwrap(), b"saved");
            }
        }
    }

    #[test]
    fn another_change_after_the_last_scan_leaves_the_final_for_retry() {
        let dir = tempfile::tempdir().unwrap();
        let open =
            || Library::open(dir.path().join("library"), PathBuf::new(), PathBuf::new()).unwrap();
        let lib = open();
        let ids = screenshot_batch(&lib, 4);
        let media = lib.root.join("media");
        for id in &ids[1..3] {
            fs::hard_link(media.join(format!("{id}.png")), dir.path().join(id)).unwrap();
        }
        let late = media.clone();
        lib.db
            .create_scalar_function(
                "late_alias",
                0,
                rusqlite::functions::FunctionFlags::default(),
                move |_| {
                    fs::hard_link(
                        late.join("Screenshot-d.png"),
                        late.join("Screenshot-D.part2"),
                    )
                    .unwrap();
                    Ok(true)
                },
            )
            .unwrap();
        lib.db
            .execute_batch(
                "CREATE TEMP TRIGGER late AFTER DELETE ON clips WHEN OLD.id='Screenshot-c'
             BEGIN SELECT late_alias(); END;",
            )
            .unwrap();
        assert!(
            lib.trash_batch(clipp_protocol::TrashAction::Delete(ids))
                .is_err()
        );
        assert_eq!(
            fs::read(media.join("Screenshot-d.png")).unwrap(),
            test_png()
        );
        assert!(lib.has_clip("Screenshot-d").unwrap());
        drop(lib);
        let lib = open();
        lib.recover().unwrap();
        assert_eq!(fs::read_dir(media).unwrap().count(), 0);
        assert_eq!(lib.used_bytes().unwrap(), 0);
    }

    #[test]
    fn batch_purge_and_eviction_keep_external_backup_links() {
        for evict in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let lib =
                Library::open(dir.path().join("library"), PathBuf::new(), PathBuf::new()).unwrap();
            let ids = screenshot_batch(&lib, 5);
            let media = lib.root.join("media");
            for id in &ids {
                fs::hard_link(media.join(format!("{id}.png")), dir.path().join(id)).unwrap();
            }
            if evict {
                lib.db.execute(
                    "INSERT INTO clips(id,title,filename,kind,duration_ms,created_ms,bytes,ready)
                     VALUES('Clip-d','Latest','Clip-d.mp4','clip',1,4,1<<30,1)", []
                ).unwrap();
                assert_eq!(lib.enforce_budget(1, "Clip-d").unwrap(), 1 << 30);
            } else {
                lib.trash_batch(clipp_protocol::TrashAction::Delete(ids.clone()))
                    .unwrap();
            }
            assert_eq!(fs::read_dir(&media).unwrap().count(), 0);
            for id in ids {
                assert!(!lib.has_clip(&id).unwrap());
                assert!(!lib.thumbnail_path(&id).exists());
                assert_eq!(fs::read(dir.path().join(id)).unwrap(), test_png());
            }
        }
    }

    #[test]
    fn purge_retries_without_removing_a_replaced_screenshot_stage() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Library::open(dir.path().into(), PathBuf::new(), PathBuf::new()).unwrap();
        let lib = open();
        let path = dir.path().join("media/Screenshot-a.png");
        let stage = path.with_extension("part");
        fs::write(&path, b"saved").unwrap();
        fs::write(&stage, b"other").unwrap();
        lib.db.execute(
            "INSERT INTO clips(id,title,filename,kind,duration_ms,created_ms,bytes,ready,trashed)
             VALUES('Screenshot-a','Screenshot','Screenshot-a.png','screenshot',0,1,5,1,1)",
            [],
        ).unwrap();
        // A pre-upgrade deletion already in progress has no trusted digest.
        let legacy = path.with_file_name("Screenshot-b.png");
        fs::write(&legacy, b"other").unwrap();
        lib.db.execute(
            "INSERT INTO clips(id,title,filename,kind,duration_ms,created_ms,bytes,ready,trashed)
             VALUES('Screenshot-b','Screenshot','Screenshot-b.png','screenshot',0,1,5,1,2)",
            [],
        ).unwrap();
        assert!(lib.purge("Screenshot-a").is_err());
        drop(lib);
        let lib = open();
        lib.recover().unwrap();
        assert!(lib.has_clip("Screenshot-a").unwrap());
        assert_eq!(fs::read(&stage).unwrap(), b"other");
        assert_eq!(fs::read(&path).unwrap(), b"saved");
        // Without the final name there's no proof that .part is our alias.
        fs::remove_file(&path).unwrap();
        lib.recover().unwrap();
        assert!(lib.has_clip("Screenshot-a").unwrap());
        assert_eq!(fs::read(&stage).unwrap(), b"other");
        fs::remove_file(&stage).unwrap();
        fs::write(&path, b"other").unwrap();
        lib.recover().unwrap();
        assert!(lib.has_clip("Screenshot-a").unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"other");
        fs::write(&path, b"saved").unwrap();
        fs::hard_link(&path, &stage).unwrap();
        drop(lib);

        let lib = open();
        lib.recover().unwrap();
        assert!(!lib.has_clip("Screenshot-a").unwrap());
        assert!(!stage.exists() && !path.exists());
        assert!(lib.has_clip("Screenshot-b").unwrap());
        assert_eq!(fs::read(legacy).unwrap(), b"other");
    }

    #[test]
    fn startup_recovers_journaled_screenshots_and_clears_orphan_parts() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Library::open(dir.path().to_owned(), PathBuf::new(), PathBuf::new()).unwrap();
        let library = open();
        let path = dir.path().join("media/Screenshot-a.png");
        fs::write(path.with_extension("part"), b"complete staged image").unwrap();
        let orphan = dir.path().join("media/Screenshot-b.part.tmp");
        fs::write(&orphan, b"partial image").unwrap();
        library
            .db
            .execute(
                "INSERT INTO clips (id,title,filename,kind,duration_ms,created_ms,bytes,ready)
             VALUES ('Screenshot-a','Screenshot','Screenshot-a.png','screenshot',0,1,21,0)",
                [],
            )
            .unwrap();
        drop(library);

        let library = open();
        library.recover().unwrap();
        assert!(!orphan.exists());
        assert_eq!(library.detail("Screenshot-a").unwrap().path, path);
        assert_eq!(fs::read(path).unwrap(), b"complete staged image");
    }
}
