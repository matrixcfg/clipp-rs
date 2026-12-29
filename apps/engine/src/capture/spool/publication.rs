mod seek;

use super::{
    Intent, Recording, Segments, create_private_dir, id, optional_metadata, partial_path, persist,
    probe_recording, same_contents,
};
use anyhow::{Context, Result, ensure};
use clipp_protocol::media::{executable, file_input, media_command, run_media};
use same_file::Handle;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};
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
            && video.audio_tracks == expected.audio_tracks
            && video.mix == expected.mix
            && (video.start.context("Missing video start")? - start).abs() <= 0.002
            && (expected.seconds - video.seconds).abs() <= offset + 0.002
            && seek::sync_samples(&reference, frames)? == seek::sync_samples(path, frames)?
            && packets(tools, &reference, frames - 1)? == packets(tools, path, frames - 1)?,
        "Recording does not match saved segments"
    );
    Ok(last_timestamp(video.seconds))
}

// On Windows tempfile also clears the temporary file attribute.
#[cfg(windows)]
fn publish(temp: TempPath, path: &Path) -> io::Result<()> {
    temp.persist_noclobber(path).map_err(Into::into)
}

#[cfg(unix)]
fn publish(mut temp: TempPath, path: &Path) -> io::Result<()> {
    crate::storage::publish_new(&temp, path)?;
    temp.disable_cleanup(true);
    Ok(())
}

// Older FFmpeg exports wrote directly to the partial. Until finalization
// they have exactly ftyp, an 8-byte free box, then an open-ended mdat.
// A probe failure alone says nothing about whether a file can be replaced.
fn unfinished(mut file: &fs::File, bytes: u64, checkpointed: bool) -> Result<bool> {
    use io::{Read, Seek, SeekFrom};
    if bytes == 0 {
        return Ok(true);
    }
    if checkpointed || bytes < 32 {
        return Ok(false);
    }
    let mut header = [0; 8];
    file.read_exact(&mut header)?;
    let size = u64::from(u32::from_be_bytes(header[..4].try_into()?));
    if &header[4..] != b"ftyp" || size < 16 || size + 16 > bytes {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(size))?;
    let mut boxes = [0; 16];
    file.read_exact(&mut boxes)?;
    Ok(&boxes == b"\0\0\0\x08free\0\0\0\0mdat")
}

// Any writer can leave this header. Keep nonempty backups outside job
// cleanup even after a successful publication.
struct Interrupted {
    dir: PathBuf,
    file: Handle,
    meta: fs::Metadata,
}

impl Interrupted {
    fn unchanged(&self) -> Result<()> {
        let current = open_final(&self.dir.join("previous"))?;
        let now = current.as_file().metadata()?;
        ensure!(
            self.file == current
                && now.len() == self.meta.len()
                && now.modified()? == self.meta.modified()?
                && unfinished(current.as_file(), now.len(), false)?,
            "Recording partial changed during recovery"
        );
        Ok(())
    }

    fn replace(&self, partial: &Path, temp: TempPath) -> Result<()> {
        create_private_dir(&self.dir)?;
        let old = self.dir.join("previous");
        fs::rename(partial, &old)?;
        if let Err(error) = self.unchanged().and_then(|_| Ok(publish(temp, partial)?)) {
            // A competing winner owns the public name. Never sweep the backup.
            crate::storage::publish_new(&old, partial)?;
            fs::remove_dir(&self.dir)?;
            return Err(error);
        }
        Ok(())
    }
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
    let staged = optional_metadata(path)?
        .is_none()
        .then(|| partial_path(job, media));
    let mut generated = None;
    let mut displaced = None;
    if let Some(partial) = &staged {
        let needs_remux = if let Some(meta) = optional_metadata(partial)? {
            ensure!(meta.is_file(), "Invalid recording partial");
            let file = Handle::from_path(partial)?;
            if unfinished(file.as_file(), meta.len(), intent.output.is_some())? {
                displaced = Some(Interrupted {
                    dir: partial.with_extension(format!("interrupted-{}", id())),
                    file,
                    meta,
                });
            }
            displaced.is_some()
        } else {
            true
        };
        if needs_remux {
            // Reserve on the volume we checked for space. The spool can be
            // on another filesystem, where publication by rename would fail.
            let temp = NamedTempFile::new_in(media)?.into_temp_path();
            generated = Some((remux(intent, &temp)?, temp));
        }
    }

    let source = generated
        .as_ref()
        .map(|(_, work)| &**work)
        .or(staged.as_deref())
        .unwrap_or(path);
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
    } else if let Some((recording, _)) = &generated {
        last_timestamp(recording.seconds)
    } else {
        // Never reuse the partial name for a comparison.
        let reference = NamedTempFile::new_in(media)?.into_temp_path();
        let expected = remux(intent, &reference)?;
        verify_legacy(job, tools, source, &meta, (reference, expected))?
    };
    if let Some(partial) = &staged {
        if let Some((_, temp)) = generated {
            if let Some(old) = &displaced {
                old.replace(partial, temp)?;
            } else {
                publish(temp, partial)?;
            }
        }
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
    if let Some(partial) = staged {
        crate::storage::publish_new(&partial, path)?;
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
    if let Some(old) = displaced
        && old.meta.len() == 0
        && old.unchanged().is_ok()
    {
        drop(old.file);
        let _ = fs::remove_file(old.dir.join("previous"));
        let _ = fs::remove_dir(old.dir);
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
            .map(|temp| {
                let (file, temp) = temp.into_parts();
                publish(temp, path)?;
                Ok::<_, io::Error>(file)
            })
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
