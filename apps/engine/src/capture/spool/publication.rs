mod seek;

use super::{
    Intent, Recording, Segments, id, move_new, optional_metadata, partial_path, persist,
    probe_recording, same_contents,
};
use anyhow::{Context, Result, ensure};
use clipp_protocol::media::{executable, file_input, media_command, run_media};
use same_file::Handle;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, io, path::Path, time::Duration};
use tempfile::{NamedTempFile, TempPath};

#[derive(Serialize, Deserialize)]
pub(super) struct Output {
    pub(super) bytes: u64,
    sha256: [u8; 32],
    last_ms: u64,
}

impl Output {
    fn verify(&self, file: &fs::File) -> Result<()> {
        ensure!(
            file.metadata()?.len() == self.bytes && digest(file)? == self.sha256,
            "Recording does not match the saved export"
        );
        Ok(())
    }
}

fn digest(mut input: impl io::Read) -> io::Result<[u8; 32]> {
    let mut hash = Sha256::new();
    io::copy(&mut input, &mut hash)?;
    Ok(hash.finalize().into())
}

fn open_final(path: &Path) -> Result<Handle> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "Invalid recording path"
    );
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Hold the final name against writes and replacement through bookmark publication.
        options.share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ);
    }
    Ok(Handle::from_file(options.open(path)?)?)
}

// Old jobs have no checkpoint. Prove identity from the pinned range.
fn verify_legacy(
    job: &Path,
    tools: &Path,
    path: &Path,
    meta: &fs::Metadata,
    (reference, expected): (TempPath, Recording),
) -> Result<u64> {
    if same_contents(path, meta, &reference)? {
        return Ok(last_timestamp(expected.seconds));
    }
    let video = probe_recording(tools, path, Segments::on_disk(job)?, expected.seconds)?;
    let frames = expected
        .frames
        .filter(|&n| n > 0)
        .context("Missing video frames")?;
    // FFmpeg 6 can subtract the edit-list offset from the last video
    // packet on a second stream copy. Bound it to one AAC packet plus
    // millisecond rounding and keep every payload and PTS/DTS check.
    let start = expected.start.context("Missing reference video start")?;
    let offset = start.clamp(0., 0.024);
    ensure!(
        video.frames == expected.frames
            && (video.start.context("Missing video start")? - start).abs() <= 0.002
            && (expected.seconds - video.seconds).abs() <= offset + 0.002
            && seek::sync_samples(&reference, frames)? == seek::sync_samples(path, frames)?
            && packets(tools, &reference, frames - 1)? == packets(tools, path, frames - 1)?,
        "Recording does not match saved segments"
    );
    Ok(last_timestamp(video.seconds))
}

// Never pass an existing file to FFmpeg for writing. Move a zero-byte
// reservation aside first, then check the moved entry in case it changed.
fn existing_partial(path: &Path) -> Result<bool> {
    let Some(meta) = optional_metadata(path)? else {
        return Ok(false);
    };
    ensure!(meta.is_file(), "Invalid recording partial");
    if meta.len() != 0 {
        return Ok(true);
    }
    let empty = path.with_extension(format!("empty-{}", id()));
    move_new(path, &empty)?;
    if !fs::symlink_metadata(&empty).is_ok_and(|m| m.is_file() && m.len() == 0) {
        move_new(&empty, path)?;
        anyhow::bail!("Recording partial changed during recovery");
    }
    fs::remove_file(empty)?;
    Ok(false)
}

pub(super) fn finish(
    job: &Path,
    tools: &Path,
    path: &Path,
    intent: &mut Intent,
    session: bool,
    remux: impl Fn(&Intent, &Path) -> Result<Recording>,
) -> Result<()> {
    let media = path.parent().context("Missing media directory")?;
    let mut staged = None;
    let mut generated = None;
    if optional_metadata(path)?.is_none() {
        let partial = partial_path(job, media);
        // A crash can leave the only complete MP4 here even before the
        // checkpoint. Only arm cleanup for a file created by this attempt.
        let temp = if existing_partial(&partial)? {
            let mut temp = TempPath::try_from_path(partial)?;
            temp.disable_cleanup(true);
            temp
        } else {
            fs::File::create_new(&partial)?;
            let mut temp = TempPath::try_from_path(partial)?;
            generated = Some(remux(intent, &temp)?);
            if intent.output.is_none() {
                temp.disable_cleanup(true);
            }
            temp
        };
        staged = Some(temp);
    }

    let source = staged.as_deref().unwrap_or(path);
    let meta = fs::symlink_metadata(source)?;
    ensure!(meta.is_file() && meta.len() > 0, "Invalid recording");
    let file = if staged.is_some() {
        Handle::from_file(fs::File::open(source)?)?
    } else {
        open_final(source)?
    };
    let last_ms = if let Some(output) = &intent.output {
        output.verify(file.as_file())?;
        output.last_ms
    } else if let Some(recording) = generated {
        last_timestamp(recording.seconds)
    } else {
        // Never reuse the partial name for a comparison. The reference
        // belongs to the job and can be discarded on any failure.
        let reference = NamedTempFile::new_in(job)?.into_temp_path();
        let expected = remux(intent, &reference)?;
        verify_legacy(job, tools, source, &meta, (reference, expected))?
    };
    if let Some(temp) = &mut staged {
        temp.disable_cleanup(true);
        if intent.output.is_none() {
            intent.output = Some(Output {
                bytes: meta.len(),
                sha256: digest(file.as_file())?,
                last_ms,
            });
            intent.bookmarks_published = false;
            persist(job, intent)?;
        }
    }

    let sidecar = path.with_extension("bookmarks.json");
    let marks = if session {
        let confirmed = staged.is_none() && intent.bookmarks_published;
        Bookmarks::prepare(&sidecar, &intent.timestamps_ms, last_ms, confirmed)?
    } else {
        None
    };
    if marks.is_some() && intent.bookmarks_published {
        // A replacement may win the no-replace race on a missing sidecar.
        intent.bookmarks_published = false;
        persist(job, intent)?;
    }
    if let Some(temp) = staged {
        temp.persist_noclobber(path)?;
    }
    let verify = || -> Result<Handle> {
        let current = open_final(path)?;
        let now = current.as_file().metadata()?;
        ensure!(
            current == file && now.len() == meta.len() && now.modified()? == meta.modified()?,
            "Recording changed during publication"
        );
        Ok(current)
    };
    let _published = verify()?;
    if let Some(marks) = marks {
        marks.publish(&sidecar, || verify().map(drop))?;
        intent.bookmarks_published = true;
        persist(job, intent)?;
    }
    Ok(())
}

fn last_timestamp(duration: f64) -> u64 {
    ((duration * 1000.) as u64).saturating_sub(1)
}

struct Bookmarks {
    data: Vec<u8>,
    temp: Option<NamedTempFile>,
}

impl Bookmarks {
    fn prepare(
        path: &Path,
        timestamps: &[u64],
        last_ms: u64,
        confirmed: bool,
    ) -> Result<Option<Self>> {
        let existing = optional_metadata(path)?;
        if let Some(meta) = &existing {
            ensure!(
                meta.is_file() && meta.len() > 0,
                "Invalid recording bookmarks"
            );
            if confirmed {
                // User edits are authoritative only after confirmed publication.
                crate::storage::Library::verify_bookmarks(path, last_ms.saturating_add(1))?;
                return Ok(None);
            }
        }
        let timestamps_ms: Vec<_> = timestamps.iter().map(|&n| n.min(last_ms)).collect();
        let data = serde_json::to_vec(&serde_json::json!({"timestamps_ms":timestamps_ms}))?;
        let mut marks = Self { data, temp: None };
        if existing.is_some() {
            marks.check(path)?;
        } else {
            use std::io::Write;
            let mut tmp = NamedTempFile::new_in(path.parent().context("Missing media directory")?)?;
            tmp.write_all(&marks.data)?;
            tmp.as_file().sync_all()?;
            marks.temp = Some(tmp);
        }
        Ok(Some(marks))
    }

    fn check(&self, path: &Path) -> Result<()> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_file() && meta.len() == self.data.len() as u64 && fs::read(path)? == self.data,
            "Conflicting recording bookmarks"
        );
        Ok(())
    }

    fn publish(mut self, path: &Path, verify_video: impl FnOnce() -> Result<()>) -> Result<()> {
        let ours = self
            .temp
            .take()
            .map(|temp| temp.persist_noclobber(path))
            .transpose()?;
        self.check(path)?;
        if let Err(error) = verify_video() {
            // Unix allows replacing an open MP4. Retract only an unchanged
            // file we just installed, never a pre-existing or edited sidecar.
            if let Some(file) = ours
                && Handle::from_file(file)? == Handle::from_path(path)?
                && self.check(path).is_ok()
            {
                fs::remove_file(path)?;
            }
            return Err(error);
        }
        Ok(())
    }
}

// Older muxers round the initial edit-list offset differently. Keep the
// relative timeline, stream descriptors, decoder configuration and every
// packet's payload hash. Stream the potentially large report into one digest.
fn packets(tools: &Path, path: &Path, last: u64) -> Result<Vec<u8>> {
    let mut command = media_command(&tools.join(executable("ffmpeg")));
    command.args(["-v", "error", "-nostdin", "-xerror"]);
    file_input(&mut command, path, "mov")
        .args([
            "-map",
            "0",
            "-c",
            "copy",
            "-bsf:v",
            &format!(
                r"setts=pts=PTS-STARTPTS:dts=DTS-STARTDTS:duration=if(eq(N\,{last})\,1\,DURATION)"
            ),
            "-bsf:a",
            "setts=pts=PTS-STARTPTS:dts=DTS-STARTDTS",
        ])
        .args(["-f", "framehash", "-hash", "sha256", "pipe:1"]);
    let deadline = Duration::from_secs(60 + fs::metadata(path)?.len() / (1024 * 1024));
    run_media(
        &mut command,
        "Verifying saved recording",
        deadline,
        || false,
        |stdout| digest(stdout).map(Vec::from),
    )
    .map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaced_video_only_retracts_new_unedited_bookmarks() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("session.bookmarks.json");
        let prepare = || Bookmarks::prepare(&path, &[4500], 4999, false)?.context("missing marks");
        let replaced = || anyhow::bail!("video replaced");
        assert!(prepare()?.publish(&path, replaced).is_err());
        assert!(!path.exists());
        let old = br#"{"timestamps_ms":[4500]}"#;
        fs::write(&path, old)?;
        assert!(prepare()?.publish(&path, replaced).is_err());
        assert_eq!(fs::read(&path)?, old);
        fs::remove_file(&path)?;
        let edited = br#"{"timestamps_ms":[3500]}"#;
        assert!(
            prepare()?
                .publish(&path, || {
                    fs::write(&path, edited)?;
                    replaced()
                })
                .is_err()
        );
        assert_eq!(fs::read(path)?, edited);
        Ok(())
    }
}
