use super::available_space;
use crate::media_process::{invoke, media_command, mp4_metadata};
use anyhow::{Context, Result, ensure};
use clipp_protocol::media::file_input;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(super) fn id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!(
        "{:x}-{:x}-{:x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}
pub(super) fn valid_id(s: &str) -> bool {
    s.len() <= 64
        && s.split('-').count() == 3
        && s.split('-')
            .all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_hexdigit()))
}
const INIT: &str = "init.mp4";

// Only absence permits recovery to proceed without a run, decoder
// configuration or published recording. A dangling link is a conflict too.
fn optional_metadata(path: &Path) -> std::io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        result => result.map(Some),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Segments {
    Transport,
    Fragmented,
}

impl Segments {
    pub fn for_codec(codec: &str) -> Self {
        if codec == "h264" {
            Self::Transport
        } else {
            Self::Fragmented
        }
    }

    fn on_disk(dir: &Path) -> Result<Self> {
        let Some(init) = optional_metadata(&dir.join(INIT))? else {
            return Ok(Self::Transport);
        };
        ensure!(init.is_file(), "Invalid recording decoder configuration");
        Ok(Self::Fragmented)
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Transport => ".ts",
            Self::Fragmented => ".m4s",
        }
    }

    pub fn part(self, index: u32) -> String {
        format!("p{index:09}{}", self.extension())
    }
}
pub(super) fn managed_job(name: &str) -> bool {
    name.strip_prefix("Clip-")
        .or_else(|| name.strip_prefix("Session-"))
        .is_some_and(valid_id)
}
fn segment_end(dir: &Path, segments: Segments) -> Result<u32> {
    scan_segments(dir, segments, |_, _| {})
}

fn scan_segments(
    dir: &Path,
    segments: Segments,
    mut visit: impl FnMut(u32, &fs::DirEntry),
) -> Result<u32> {
    let mut end = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(digits) = name
            .to_str()
            .and_then(|s| s.strip_prefix('p')?.strip_suffix(segments.extension()))
            .filter(|s| s.len() == 9)
        else {
            continue;
        };
        if let Ok(n) = digits.parse::<u32>() {
            end = end.max(n + 1);
            // Parsing also accepts a leading '+'. Keep the old bounds, but
            // only the exact name produced by part() can prove a pin.
            if !digits.starts_with('+') {
                visit(n, &entry);
            }
        }
    }
    Ok(end)
}

#[derive(Serialize, Deserialize)]
pub(super) struct Intent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game: Option<String>,
    pub run: String,
    pub start: u32,
    pub end: Option<f64>,
    #[serde(default)]
    pub timestamps_ms: Vec<u64>,
}

pub(super) struct Job {
    pub dir: PathBuf,
    pub intent: Intent,
    pub next: u32,
    pub failed: bool,
}

fn persist(dir: &Path, intent: &Intent) -> Result<()> {
    let tmp = dir.join("intent.new");
    let mut f = fs::File::create(&tmp)?;
    f.write_all(&serde_json::to_vec(intent)?)?;
    f.sync_all()?;
    drop(f);
    fs::rename(tmp, dir.join("intent.json"))?;
    Ok(())
}
fn read_intent(dir: &Path) -> Result<Intent> {
    const LIMIT: u64 = 128 * 1024;
    let mut bytes = Vec::new();
    fs::File::open(dir.join("intent.json"))?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= LIMIT as usize,
        "Capture intent exceeds 128 KiB"
    );
    let mut intent: Intent = serde_json::from_slice(&bytes)?;
    intent.game = intent.game.filter(|name| super::games::valid_name(name));
    ensure!(
        valid_id(&intent.run)
            && intent.timestamps_ms.len() <= 4096
            && intent
                .end
                .is_none_or(|t| t.is_finite() && t > intent.start as f64 && t <= u32::MAX as f64),
        "Invalid capture intent"
    );
    Ok(intent)
}
fn pin_file(run: &Path, job: &Path, name: &str) -> Result<()> {
    let dest = job.join(name);
    if !dest.is_file() {
        let src = run.join(name);
        if fs::hard_link(&src, &dest).is_err() {
            // exFAT has no hard links. Publish the copy only when every packet is on disk.
            let tmp = job.join("link.tmp");
            fs::copy(src, &tmp)?;
            fs::rename(tmp, dest)?;
        }
    }
    Ok(())
}

impl Job {
    pub fn create(
        base: &Path,
        kind: &str,
        run: String,
        start: u32,
        end: Option<f64>,
        game: Option<String>,
    ) -> Result<Self> {
        let dir = base.join(format!("{kind}-{}", id()));
        fs::create_dir(&dir)?;
        let intent = Intent {
            game,
            run,
            start,
            end,
            timestamps_ms: Vec::new(),
        };
        persist(&dir, &intent)?;
        Ok(Self {
            dir,
            intent,
            next: start,
            failed: false,
        })
    }
    pub fn load(dir: PathBuf) -> Result<Self> {
        let intent = read_intent(&dir)?;
        let next = intent.start;
        Ok(Self {
            dir,
            intent,
            next,
            failed: false,
        })
    }
    pub fn recover(&mut self, run: &Path) -> Result<()> {
        // Resolve both locations before persisting a possibly shorter end.
        // Either copy of init.mp4 identifies fragments in both directories.
        let mut segments = Segments::on_disk(&self.dir)?;
        let in_run = if let Some(meta) = optional_metadata(run)? {
            ensure!(meta.is_dir(), "Invalid recording run directory");
            if Segments::on_disk(run)? == Segments::Fragmented {
                segments = Segments::Fragmented;
            }
            segment_end(run, segments)?
        } else {
            0
        };
        let linked = segment_end(&self.dir, segments)?;
        self.finish_recovery(run, linked.max(in_run), segments)
    }

    fn finish_recovery(&mut self, run: &Path, closed: u32, segments: Segments) -> Result<()> {
        let start = self.intent.start;
        let end = self.intent.end.unwrap_or(closed as f64).min(closed as f64);
        ensure!(end > start as f64, "No completed GOP survived");
        self.finish_at(end)?;

        // A pin can disappear during the durable write. Check the job afresh
        // and use the same format for both the prefix and any missing parts.
        if segments == Segments::Fragmented {
            pin_file(run, &self.dir, INIT)?;
        }
        // Entries can arrive in any order. Cap the cache at one day of
        // one-second segments, regardless of the highest index on disk.
        let limit = end.ceil() as u32;
        let mut pinned = vec![false; (limit - start).min(24 * 60 * 60) as usize];
        let scan = scan_segments(&self.dir, segments, |n, entry| {
            if let Some(i) = n.checked_sub(start)
                && let Some(slot) = pinned.get_mut(i as usize)
                && entry.file_type().is_ok_and(|t| t.is_file())
            {
                *slot = true;
            }
        });

        if scan.is_ok() {
            self.next = start + pinned.iter().take_while(|&&present| present).count() as u32;
        }
        self.pin_parts(run, segments, limit)
    }
    pub fn finish_at(&mut self, time: f64) -> Result<()> {
        let end = self.intent.end.replace(time);
        if let Err(e) = persist(&self.dir, &self.intent) {
            self.intent.end = end;
            return Err(e);
        }
        Ok(())
    }

    pub fn remember_game(&mut self, name: &str) {
        self.intent.game = Some(name.into());
        if let Err(error) = persist(&self.dir, &self.intent) {
            // Finishing or bookmarking will retry persistence without interrupting capture.
            eprintln!("Could not checkpoint the session game: {error}");
        }
    }
    pub fn bookmark(&mut self, seconds: f64) -> Result<()> {
        let time_ms = ((seconds - self.intent.start as f64).max(0.0) * 1000.0).round() as u64;
        if self.intent.timestamps_ms.last() == Some(&time_ms) {
            return Ok(());
        }
        ensure!(
            self.intent.timestamps_ms.len() < 4096,
            "This session already has 4096 bookmarks"
        );
        self.intent.timestamps_ms.push(time_ms);
        if let Err(e) = persist(&self.dir, &self.intent) {
            self.intent.timestamps_ms.pop();
            return Err(e);
        }
        Ok(())
    }
    pub fn pin(&mut self, run: &Path, closed: u32) -> Result<()> {
        let limit = self
            .intent
            .end
            .map_or(closed, |t| (t.ceil() as u32).min(closed));
        if self.next >= limit {
            return Ok(());
        }
        let segments = self.pin_format(run)?;
        self.pin_parts(run, segments, limit)
    }

    fn pin_format(&self, run: &Path) -> Result<Segments> {
        // Pin decoder configuration before any fragment, including on a
        // nonzero replay cut. Recovery can then operate without the live run.
        if Segments::on_disk(run)? == Segments::Fragmented {
            pin_file(run, &self.dir, INIT)?;
        }
        Segments::on_disk(&self.dir)
    }

    fn pin_parts(&mut self, run: &Path, segments: Segments, limit: u32) -> Result<()> {
        while self.next < limit {
            pin_file(run, &self.dir, &segments.part(self.next))?;
            self.next += 1;
        }
        Ok(())
    }
    pub fn ready(&self) -> bool {
        !self.failed
            && self
                .intent
                .end
                .is_some_and(|t| self.next >= t.ceil() as u32 && t > self.intent.start as f64)
    }
}

pub(super) fn export(job: &Path, tools: &Path, media: &Path) -> Result<(PathBuf, String)> {
    let partial = media.join(format!(
        ".{}.partial",
        job.file_name().unwrap().to_string_lossy()
    ));
    if partial.is_file() {
        fs::remove_file(&partial)?;
    }
    let result = export_with_capacity(job, tools, media, available_space(media)?);
    if result.is_err() {
        let _ = fs::remove_file(partial);
    }
    result
}

fn export_with_capacity(
    job: &Path,
    tools: &Path,
    media: &Path,
    free: u64,
) -> Result<(PathBuf, String)> {
    let spec = read_intent(job)?;
    let end = spec.end.context("Session is still recording")?;
    let duration = end - spec.start as f64;
    ensure!(duration > 0., "Recording has no completed frames");
    let stem = job.file_name().unwrap().to_string_lossy();
    let kind = if stem.starts_with("Session-") {
        "session"
    } else {
        "clip"
    };
    let final_path = media.join(format!("{stem}.mp4"));
    let segments = Segments::on_disk(job)?;
    if let Some(meta) = optional_metadata(&final_path)? {
        verify_existing(job, tools, &final_path, &meta, segments, duration)
            .context("Cannot verify existing recording. Saved segments are retained")?;
        return Ok((final_path, kind.into()));
    }
    // Both segment formats retain one clock across cuts.
    let fragmented = segments == Segments::Fragmented;
    let version = if fragmented { 7 } else { 3 };
    let mut list = BufWriter::new(fs::File::create(job.join("inputs.m3u8"))?);
    writeln!(
        list,
        "#EXTM3U\n#EXT-X-VERSION:{version}\n#EXT-X-TARGETDURATION:1\n#EXT-X-PLAYLIST-TYPE:VOD"
    )?;
    let count = end.ceil() as u32;
    let mut bytes = 0u64;
    if fragmented {
        writeln!(list, "#EXT-X-MAP:URI=\"{INIT}\"")?;
        bytes = fs::metadata(job.join(INIT))?.len();
    }
    for i in spec.start..count {
        let name = segments.part(i);
        bytes += fs::metadata(job.join(&name))?.len();
        writeln!(list, "#EXTINF:1.0,\n{name}")?;
    }
    writeln!(list, "#EXT-X-ENDLIST")?;
    list.flush()?;
    drop(list);
    ensure!(
        free > bytes + (32 << 20),
        "Insufficient free space to finalize recording. Saved segments are retained"
    );
    let temp_path = media.join(format!(".{stem}.partial"));
    let mut remux = media_command(&tools.join(clipp_protocol::media::executable("ffmpeg")));
    remux.current_dir(job).args([
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "hls",
        "-protocol_whitelist",
        "file",
        "-i",
        "inputs.m3u8",
        "-map",
        "0:v:0",
        "-map",
        "0:a?",
        "-c",
        "copy",
        "-t",
        &format!("{duration:.6}"),
    ]);
    if !fragmented {
        remux.args(["-bsf:a", "aac_adtstoasc"]);
    }
    remux.args([
        "-metadata:s:a:0",
        "handler_name=Recording mix",
        "-metadata:s:a:1",
        "handler_name=System and applications",
        "-metadata:s:a:2",
        "handler_name=Microphone",
    ]);
    mp4_metadata(&mut remux, spec.game.as_deref());
    remux.args(["-f", "mp4"]).arg(&temp_path);
    // Scale the deadline for long sessions on slow local drives.
    let deadline = Duration::from_secs(60 + bytes / (1024 * 1024));
    invoke(&mut remux, "Recording remux", deadline).map_err(anyhow::Error::msg)?;
    let info = probe_recording(tools, &temp_path)?;
    let length = checked_duration(&info, segments, duration)?;
    if kind == "session" {
        let last_ms = ((length * 1000.0) as u64).saturating_sub(1);
        let timestamps_ms: Vec<_> = spec
            .timestamps_ms
            .into_iter()
            .map(|n| n.min(last_ms))
            .collect();
        let tmp = media.join(format!(".{stem}.bookmarks.partial"));
        let mut f = fs::File::create(&tmp)?;
        serde_json::to_writer(&mut f, &serde_json::json!({"timestamps_ms":timestamps_ms}))?;
        f.sync_all()?;
        drop(f);
        fs::rename(tmp, final_path.with_extension("bookmarks.json"))?;
    }
    // A conflicting file may have appeared while the remux was running.
    tempfile::TempPath::try_from_path(temp_path)?.persist_noclobber(&final_path)?;
    Ok((final_path, kind.into()))
}

fn probe_recording(tools: &Path, path: &Path) -> Result<serde_json::Value> {
    let mut probe = media_command(&tools.join(clipp_protocol::media::executable("ffprobe")));
    probe.args([
        "-v",
        "error",
        "-select_streams",
        "V:0",
        "-show_entries",
        "stream=codec_name,duration,nb_frames:format=duration",
        "-of",
        "json",
    ]);
    file_input(&mut probe, path, "mov");
    let output = invoke(&mut probe, "Recording probe", Duration::from_secs(30))
        .map_err(anyhow::Error::msg)?;
    serde_json::from_slice(&output).context("Probing completed capture")
}

fn checked_duration(info: &serde_json::Value, segments: Segments, duration: f64) -> Result<f64> {
    let length: f64 = info["format"]["duration"]
        .as_str()
        .context("Missing recorded duration")?
        .parse()?;
    ensure!(
        matches!(
            (segments, info["streams"][0]["codec_name"].as_str()),
            (Segments::Transport, Some("h264")) | (Segments::Fragmented, Some("hevc" | "av1"))
        ) && length.is_finite()
            && length > 0.
            && length + 1. >= duration,
        "Incomplete encoded capture; saved segments are retained"
    );
    Ok(length)
}

fn verify_existing(
    job: &Path,
    tools: &Path,
    path: &Path,
    original: &fs::Metadata,
    segments: Segments,
    duration: f64,
) -> Result<()> {
    ensure!(
        original.is_file() && original.len() > 0,
        "Invalid existing recording"
    );
    let info = probe_recording(tools, path)?;
    let length = checked_duration(&info, segments, duration)?;
    let video = &info["streams"][0];
    let seconds: f64 = video["duration"]
        .as_str()
        .context("Missing video duration")?
        .parse()?;
    // The final GOP may be partial, but audio alone cannot prove it survived.
    ensure!(
        seconds > duration.ceil() - 1. && seconds <= duration + 1. && length <= duration + 1.,
        "Existing recording duration does not match the saved range"
    );
    if segments == Segments::Fragmented {
        let init = probe_recording(tools, &job.join(INIT))?;
        ensure!(
            video["codec_name"] == init["streams"][0]["codec_name"],
            "Existing recording codec does not match the saved fragments"
        );
    }

    // A truncated fast-start MP4 can still report its original duration and
    // frame count. Check the packets without decoding or rewriting the file.
    let frames: u64 = video["nb_frames"]
        .as_str()
        .context("Missing video frame count")?
        .parse()?;
    let mut check = media_command(&tools.join(clipp_protocol::media::executable("ffmpeg")));
    check.args([
        "-v",
        "error",
        "-nostdin",
        "-xerror",
        "-stats_period",
        "86400",
        "-progress",
        "pipe:1",
    ]);
    file_input(&mut check, path, "mov").args(["-map", "0", "-c", "copy", "-f", "null", "-"]);
    let deadline = Duration::from_secs(60 + original.len() / (1024 * 1024));
    let progress =
        invoke(&mut check, "Checking recording packets", deadline).map_err(anyhow::Error::msg)?;
    let actual = std::str::from_utf8(&progress)?
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("frame="))
        .and_then(|value| value.trim().parse::<u64>().ok());
    ensure!(
        frames > 0 && actual == Some(frames),
        "Incomplete recording packets"
    );
    let current = fs::symlink_metadata(path)?;
    ensure!(
        current.is_file()
            && current.len() == original.len()
            && current.modified()? == original.modified()?,
        "Existing recording changed during verification"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(windows, ignore = "requires scripts/fetch-media.ps1")]
    fn existing_recording_retry_checks_the_video_and_preserves_conflicts() -> Result<()> {
        #[cfg(windows)]
        let tools = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/media")
            .canonicalize()?;
        #[cfg(not(windows))]
        let tools = crate::media_process::media_dir()?;
        let root = tempfile::tempdir()?;
        let media = root.path();
        let mut job = Job::create(media, "Session", id(), 7, Some(9.75), None)?;
        job.bookmark(8.)?;
        let fixture = |args: &[&str]| -> Result<()> {
            let mut command =
                media_command(&tools.join(clipp_protocol::media::executable("ffmpeg")));
            command
                .current_dir(&job.dir)
                .args(["-nostdin", "-v", "error", "-f", "lavfi"])
                .args(["-i", "testsrc2=s=64x48:r=12:d=3", "-threads", "1"])
                .args(args);
            invoke(
                &mut command,
                "Generating recording fixture",
                Duration::from_secs(30),
            )
            .map_err(anyhow::Error::msg)?;
            Ok(())
        };
        fixture(&[
            "-c:v",
            "libx264",
            "-bf",
            "0",
            "-g",
            "12",
            "-f",
            "hls",
            "-hls_time",
            "1",
            "-start_number",
            "7",
            "-hls_segment_filename",
            "p%09d.ts",
            "fixture.m3u8",
        ])?;
        let (path, kind) = export(&job.dir, &tools, media)?;
        let intact = fs::read(&path)?;
        let bookmarks = path.with_extension("bookmarks.json");
        fs::write(&bookmarks, b"preserve edited bookmarks")?;
        let retry = || export_with_capacity(&job.dir, &tools, media, 0);
        assert_eq!(retry()?, (path.clone(), kind));
        assert_eq!(fs::read(&path)?, intact);
        assert_eq!(fs::read(&bookmarks)?, b"preserve edited bookmarks");

        fixture(&["-c:v", "libx264", "-t", "1", "short.mp4"])?;
        fixture(&["-c:v", "mpeg4", "wrong.mp4"])?;
        for conflict in [
            b"invalid MP4".to_vec(),
            fs::read(job.dir.join("short.mp4"))?,
            fs::read(job.dir.join("wrong.mp4"))?,
            intact[..intact.len() - 1].to_vec(),
            intact[..intact.len() / 2].to_vec(),
        ] {
            fs::write(&path, &conflict)?;
            assert!(retry().is_err());
            assert_eq!(fs::read(&path)?, conflict);
            assert_eq!(fs::read(&bookmarks)?, b"preserve edited bookmarks");
            assert!(job.dir.join("p000000009.ts").is_file());
        }
        Ok(())
    }

    #[test]
    fn generated_ids_are_private_path_components() {
        assert!(valid_id(&id()));
        for bad in ["..", "..-aa-d", "1--2", "1-2-3/4", "A:foo-2-3"] {
            assert!(!valid_id(bad));
        }
    }

    #[test]
    fn full_bookmark_journal_preserves_the_complete_intent() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let game = Some("Fixture \"A\"".into());
        let mut job = Job::create(parent.path(), "Session", id(), 4, None, game)?;
        job.intent.timestamps_ms = (1..4096).map(|i| i * 1000).collect();
        job.bookmark(4100.)?;

        let mut expected = Vec::new();
        serde_json::to_writer(&mut expected, &job.intent)?;
        assert_eq!(fs::read(job.dir.join("intent.json"))?, expected);
        assert!(!job.dir.join("intent.new").exists());
        let mut saved = Job::load(job.dir)?;
        assert_eq!(saved.intent.timestamps_ms, job.intent.timestamps_ms);
        assert_eq!(saved.intent.timestamps_ms.last(), Some(&4_096_000));
        assert!(saved.bookmark(4101.).is_err());
        Ok(())
    }

    #[test]
    fn failed_checkpoint_rolls_back_to_the_recoverable_intent() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let mut job = Job::create(parent.path(), "Session", id(), 0, None, None)?;
        job.bookmark(1.)?;
        let pending = job.dir.join("intent.new");
        fs::create_dir(&pending)?;
        assert!(job.bookmark(2.).is_err());
        assert!(job.finish_at(3.).is_err());
        assert_eq!(job.intent.timestamps_ms, [1000]);
        assert_eq!(job.intent.end, None);
        assert_eq!(
            fs::read(job.dir.join("intent.json"))?,
            serde_json::to_vec(&job.intent)?
        );

        fs::remove_dir(&pending)?;
        job.bookmark(2.)?;
        assert_eq!(Job::load(job.dir)?.intent.timestamps_ms, [1000, 2000]);
        Ok(())
    }

    #[test]
    fn recovery_bounds_intent_size_and_bookmark_count() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("clipp-intent-{}", id()));
        fs::create_dir(&dir)?;
        let path = dir.join("intent.json");
        fs::write(&path, vec![b' '; 128 * 1024 + 1])?;
        assert!(read_intent(&dir).is_err());
        let intent = Intent {
            game: None,
            run: id(),
            start: 0,
            end: Some(2.),
            timestamps_ms: vec![0; 4097],
        };
        fs::write(path, serde_json::to_vec(&intent)?)?;
        assert!(read_intent(&dir).is_err());
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn fragmented_replay_keeps_decoder_config_after_run_removal() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let run = parent.path().join("input");
        fs::create_dir(&run)?;
        fs::write(run.join(INIT), b"decoder configuration")?;
        fs::write(run.join(Segments::Fragmented.part(8)), b"fragment")?;
        fs::write(run.join("p000000009.m4s.tmp"), b"in progress")?;
        assert_eq!(segment_end(&run, Segments::on_disk(&run)?)?, 9);
        let mut job = Job::create(parent.path(), "Clip", id(), 8, Some(8.5), None)?;
        job.pin(&run, 9)?;
        fs::remove_dir_all(&run)?;

        let mut saved = Job::load(job.dir)?;
        saved.recover(&run)?;
        assert!(saved.ready());
        assert_eq!(fs::read(saved.dir.join(INIT))?, b"decoder configuration");
        let _ = export_with_capacity(&saved.dir, parent.path(), parent.path(), 0).unwrap_err();
        let list = fs::read_to_string(saved.dir.join("inputs.m3u8"))?;
        assert!(list.contains("#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1.0,\np000000008.m4s"));
        Ok(())
    }

    #[test]
    fn recovery_restores_a_pin_lost_after_the_initial_scan() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let run = parent.path().join("input");
        fs::create_dir(&run)?;
        let mut job = Job::create(parent.path(), "Session", id(), 7, None, None)?;
        let part = "p000000007.ts";
        fs::write(run.join(part), b"surviving source")?;
        fs::write(job.dir.join(part), b"initial pin")?;
        let segments = Segments::Transport;
        let closed = segment_end(&job.dir, segments)?.max(segment_end(&run, segments)?);
        fs::remove_file(job.dir.join(part))?;
        job.finish_recovery(&run, closed, segments)?;
        fs::remove_dir_all(run)?;
        assert!(job.ready());
        assert_eq!(fs::read(job.dir.join(part))?, b"surviving source");
        Ok(())
    }

    #[test]
    fn recovery_uses_the_runs_decoder_config_before_trusting_pins() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let run = parent.path().join("input");
        fs::create_dir(&run)?;
        let mut job = Job::create(parent.path(), "Clip", id(), 8, None, None)?;
        fs::write(job.dir.join("p000000008.ts"), b"wrong format")?;
        fs::write(run.join(INIT), b"decoder configuration")?;
        fs::write(run.join("p000000008.m4s"), b"fragment")?;
        job.recover(&run)?;
        assert!(job.ready());
        assert_eq!(fs::read(job.dir.join(INIT))?, b"decoder configuration");
        assert_eq!(fs::read(job.dir.join("p000000008.m4s"))?, b"fragment");
        Ok(())
    }

    #[test]
    fn recovery_does_not_skip_non_files_or_infer_pins_from_sparse_bounds() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let run = parent.path().join("missing");
        let mut job = Job::create(parent.path(), "Session", id(), 0, None, None)?;
        fs::write(job.dir.join("p999999999.ts"), b"far away")?;
        fs::create_dir(job.dir.join("p000000001.ts"))?;
        fs::write(job.dir.join("p000000000.ts"), b"first")?;
        assert!(job.recover(&run).is_err());
        assert_eq!(job.next, 1);
        assert_eq!(job.intent.end, Some(1_000_000_000.0));
        assert!(!job.ready());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn recovery_checks_the_target_of_a_symlink() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let run = parent.path().join("missing");
        let mut job = Job::create(parent.path(), "Session", id(), 0, None, None)?;
        std::os::unix::fs::symlink("missing", job.dir.join("p000000000.ts"))?;
        assert!(job.recover(&run).is_err());
        assert_eq!(job.next, 0);
        assert!(!job.ready());
        Ok(())
    }

    #[test]
    fn out_of_space_preserves_linked_gops_and_restartable_intent() -> Result<()> {
        let parent = std::env::temp_dir().join(format!("clipp-space-{}", id()));
        fs::create_dir(&parent)?;
        let run = parent.join("input");
        fs::create_dir(&run)?;
        fs::write(run.join(Segments::Transport.part(4)), b"encoded segment")?;
        let mut job = Job::create(&parent, "Clip", id(), 4, Some(4.5), Some("Fixture".into()))?;
        job.pin(&run, 5)?;
        fs::remove_dir_all(run)?;
        let err = export_with_capacity(&job.dir, &parent, &parent, 1).unwrap_err();
        assert!(err.to_string().contains("Insufficient free space"));
        assert_eq!(
            fs::read(job.dir.join(Segments::Transport.part(4)))?,
            b"encoded segment"
        );
        assert_eq!(Job::load(job.dir.clone())?.intent.end, Some(4.5));
        assert_eq!(
            Job::load(job.dir.clone())?.intent.game.as_deref(),
            Some("Fixture")
        );
        assert!(
            !parent
                .join(format!(
                    "{}.mp4",
                    job.dir.file_name().unwrap().to_string_lossy()
                ))
                .exists()
        );
        fs::remove_dir_all(parent)?;
        Ok(())
    }
}
