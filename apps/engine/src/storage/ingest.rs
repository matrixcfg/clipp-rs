use super::{
    Library, checked,
    files::{copy_new, copy_open, open_import_source, publish_new, recording_name, unique_suffix},
    video::VideoInput,
};
use clipp_protocol::Clip;
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{self, Seek},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

impl Library {
    pub fn import(&self, path: &Path) -> Result<bool, String> {
        let source = checked(fs::canonicalize(path))?;
        let mut locked_source = checked(open_import_source(&source))?;
        let meta = checked(locked_source.metadata())?;
        if !meta.is_file() {
            return Err("Choose a local video file".into());
        }
        let mut digest = Sha256::new();
        if checked(io::copy(&mut locked_source, &mut digest))? != meta.len() {
            return Err("The video changed during import".into());
        }
        let digest: [u8; 32] = digest.finalize().into();
        let duplicate: Option<(bool, i64, String)> = checked(
            self.db
                .query_row(
                    "SELECT ready, trashed, id FROM clips WHERE source_sha256=?1",
                    [&digest[..]],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional(),
        )?;
        match duplicate {
            Some((true, 0, _)) => return Ok(false),
            Some((_, 1, _)) => {
                return Err("This video is already in Trash. Restore it to re-add it.".into());
            }
            Some((_, 2, _)) => return Err("This video is pending permanent deletion.".into()),
            Some((false, 0, id)) => {
                if self
                    .recover_pending(&self.managed_dir("media")?, &id, &Default::default())
                    .map_err(|e| format!("This import is still pending library recovery. {e}"))?
                {
                    return Ok(true);
                }
                return Err("The pending import's files are missing.".into());
            }
            Some(_) => return Err("This import is pending library recovery.".into()),
            None => (),
        }
        // Windows holds FILE_SHARE_READ through the journal insert. On Unix
        // the name may already refer to an entirely different video.
        #[cfg(windows)]
        let video = VideoInput::Path(&source);
        #[cfg(unix)]
        let video = VideoInput::Open(&locked_source);
        let input = self.probe_input(video)?;
        let id = format!("Import-{}", unique_suffix());
        let filename = format!("{id}.mp4");
        let media = self.managed_dir("media")?;
        let target = self.root.join("media").join(&filename);
        let staging = target.with_extension("part");
        // A failed conversion can leave partial output. Keep it separate from
        // existing stages until the input and the output have both been checked.
        let scratch = checked(tempfile::tempdir_in(media))?;
        let output_path = scratch.path().join("video.mp4");
        let title = path
            .file_stem()
            .unwrap_or(OsStr::new("Imported video"))
            .to_string_lossy();
        let mp4 = source
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"));
        if mp4 && input.mov && input.h264 && input.aac {
            checked(locked_source.rewind())?;
            checked(copy_open(&mut locked_source, &output_path, None))?;
        } else {
            self.normalize(video, &output_path, &input)?;
            checked(
                File::options()
                    .write(true)
                    .open(&output_path)
                    .and_then(|file| file.sync_all()),
            )?;
        }
        #[cfg(unix)]
        {
            let after = checked(locked_source.metadata())?;
            if after.len() != meta.len() || checked(after.modified())? != checked(meta.modified())?
            {
                return Err("The video changed during import".into());
            }
        }
        let output = self.probe(&output_path)?;
        if input.duration_ms.abs_diff(output.duration_ms) > (input.duration_ms / 20).max(1000) {
            return Err("Imported video duration does not match the source".into());
        }
        let clip = Clip {
            favorite: false,
            id,
            title: title.into_owned(),
            path: target,
            thumbnail: None,
            game: input.game,
            game_icon: None,
            kind: "import".into(),
            duration_ms: output.duration_ms,
            created_ms: epoch_millis(SystemTime::now()),
            bytes: checked(fs::metadata(&output_path))?.len(),
            trashed: false,
            bookmarks_ms: Vec::new(),
        };
        checked(publish_new(&output_path, &staging))?;
        // Once inserted, recovery owns the staging file even on failure.
        let verified = self.journal(&clip, &filename, &staging, Some(&digest))?;
        drop(locked_source);
        self.publish(&clip, &staging, &verified)?;
        Ok(true)
    }

    pub fn ingest_recording(&self, path: &Path, kind: &str) -> Result<(), String> {
        let path = checked(fs::canonicalize(path))?;
        let media = checked(fs::canonicalize(self.root.join("media")))?;
        if path.parent() != Some(media.as_path()) {
            return Err("Recording is outside the library media directory".into());
        }
        let filename = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
        let Some((id, genre)) = recording_name(filename) else {
            return Err("Recording filename is invalid".into());
        };
        if kind != genre {
            return Err("Recording filename and kind disagree".into());
        }
        // A startup scan can find a competing MP4 before capture verifies it.
        self.ensure_recording_released(id)?;
        let path = self.root.join("media").join(filename);
        if self.has_clip(id)? {
            self.try_thumbnail(id, &path);
            return Ok(());
        }
        let metadata = checked(fs::metadata(&path))?;
        if !metadata.is_file() {
            return Err("Recording is not a regular file".into());
        }
        let probe = self.probe(&path)?;
        let title = if kind == "session" {
            "Session"
        } else {
            "Replay clip"
        };
        let clip = Clip {
            favorite: false,
            id: id.into(),
            title: title.into(),
            path,
            thumbnail: None,
            game: probe.game,
            game_icon: None,
            kind: kind.into(),
            duration_ms: probe.duration_ms,
            created_ms: epoch_millis(
                metadata
                    .created()
                    .or_else(|_| metadata.modified())
                    .unwrap_or_else(|_| SystemTime::now()),
            ),
            bytes: metadata.len(),
            trashed: false,
            bookmarks_ms: Vec::new(),
        };
        self.try_thumbnail(&clip.id, &clip.path);
        self.insert(&clip, filename, None, None)?;
        Ok(())
    }

    pub fn export(&self, id: &str, destination: &Path) -> Result<(), String> {
        let clip = self.detail(id)?;
        let target = checked(std::path::absolute(destination))?;
        let parent = target.parent().ok_or("Choose a destination file")?;
        let extension = if clip.kind == "screenshot" {
            "png"
        } else {
            "mp4"
        };
        if !target
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(extension))
        {
            return Err(format!("Choose a .{extension} destination file"));
        }
        let staging = parent.join(format!(".clipp-export-{}.part", unique_suffix()));
        checked(copy_new(&clip.path, &staging, Some(&target)))?;
        let result = checked(publish_new(&staging, &target));
        if result.is_err() {
            let _ = fs::remove_file(staging);
        }
        result
    }
}

pub(super) fn epoch_millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
