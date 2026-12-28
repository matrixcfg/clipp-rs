use super::{Intent, Segments, optional_metadata, persist, probe_recording, same_contents};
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

pub(super) fn finish(
    job: &Path,
    tools: &Path,
    path: &Path,
    intent: &mut Intent,
    session: bool,
    remux: impl FnOnce(&Intent) -> Result<(TempPath, f64)>,
) -> Result<()> {
    let (staged, file, meta, last_ms) = if let Some(meta) = optional_metadata(path)? {
        ensure!(
            meta.is_file() && meta.len() > 0,
            "Invalid existing recording"
        );
        let file = open_final(path)?;
        let last_ms = if let Some(output) = &intent.output {
            ensure!(
                meta.len() == output.bytes && digest(file.as_file())? == output.sha256,
                "Recording does not match the saved export"
            );
            output.last_ms
        } else {
            // Old jobs have no checkpoint. Prove identity from the pinned range.
            let (reference, duration) = remux(intent)?;
            if same_contents(path, &meta, &reference)? {
                last_timestamp(duration)
            } else {
                let seconds = probe_recording(tools, path, Segments::on_disk(job)?, duration)?;
                ensure!(
                    (duration - seconds).abs() <= 0.002
                        && packets(tools, &reference)? == packets(tools, path)?,
                    "Recording does not match saved segments"
                );
                last_timestamp(seconds)
            }
        };
        (None, file, meta, last_ms)
    } else {
        let (temp, duration) = remux(intent)?;
        let file = Handle::from_file(fs::File::open(&temp)?)?;
        let meta = file.as_file().metadata()?;
        ensure!(meta.len() > 0, "Empty recording");
        let last_ms = last_timestamp(duration);
        // Commit the identity of this exact mux before it can become visible.
        // A restart after the rename needs neither remux space nor the same tools.
        intent.output = Some(Output {
            bytes: meta.len(),
            sha256: digest(file.as_file())?,
            last_ms,
        });
        persist(job, intent)?;
        (Some(temp), file, meta, last_ms)
    };

    let sidecar = path.with_extension("bookmarks.json");
    let marks = if session {
        prepare_bookmarks(&sidecar, &intent.timestamps_ms, last_ms, staged.is_some())?
    } else {
        None
    };
    if let Some(temp) = staged {
        temp.persist_noclobber(path)?;
    }
    // A competing file must never receive this session's timestamps. If
    // interrupted here, the intent still contains all marks for the retry.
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
        marks.persist_noclobber(sidecar)?;
        verify()?;
    }
    Ok(())
}

fn last_timestamp(duration: f64) -> u64 {
    ((duration * 1000.) as u64).saturating_sub(1)
}

fn prepare_bookmarks(
    path: &Path,
    timestamps: &[u64],
    last_ms: u64,
    new_video: bool,
) -> Result<Option<NamedTempFile>> {
    let existing = optional_metadata(path)?;
    if let Some(meta) = &existing {
        ensure!(meta.is_file(), "Invalid recording bookmarks");
        if !new_video {
            // The published session may already have user edits.
            return Ok(None);
        }
    }
    let timestamps_ms: Vec<_> = timestamps.iter().map(|&n| n.min(last_ms)).collect();
    let data = serde_json::to_vec(&serde_json::json!({"timestamps_ms":timestamps_ms}))?;
    if let Some(meta) = existing {
        // Older versions published bookmarks first. Reuse only matching orphans.
        ensure!(
            meta.len() == data.len() as u64 && fs::read(path)? == data,
            "Conflicting recording bookmarks"
        );
        return Ok(None);
    }
    use std::io::Write;
    let mut tmp = NamedTempFile::new_in(path.parent().context("Missing media directory")?)?;
    tmp.write_all(&data)?;
    tmp.as_file().sync_all()?;
    Ok(Some(tmp))
}

// Older muxers round the initial edit-list offset differently. Keep the
// relative timeline, stream descriptors, decoder configuration and every
// packet's payload hash. Stream the potentially large report into one digest.
fn packets(tools: &Path, path: &Path) -> Result<Vec<u8>> {
    let mut command = media_command(&tools.join(executable("ffmpeg")));
    command.args(["-v", "error", "-nostdin", "-xerror"]);
    file_input(&mut command, path, "mov")
        .args([
            "-map",
            "0",
            "-c",
            "copy",
            "-bsf",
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
