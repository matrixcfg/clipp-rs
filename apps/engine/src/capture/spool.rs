use super::available_space;
use crate::media_process::{invoke, media_command, mp4_metadata};
use anyhow::{Context, Result, ensure};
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

    fn on_disk(dir: &Path) -> Self {
        if dir.join(INIT).is_file() {
            Self::Fragmented
        } else {
            Self::Transport
        }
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
fn segment_end(dir: &Path) -> Result<u32> {
    scan_segments(dir, Segments::on_disk(dir), |_, _| {})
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
        let linked = segment_end(&self.dir)?;
        let in_run = if run.is_dir() { segment_end(run)? } else { 0 };
        self.finish_recovery(run, linked.max(in_run))
    }

    fn finish_recovery(&mut self, run: &Path, closed: u32) -> Result<()> {
        let start = self.intent.start;
        let end = self.intent.end.unwrap_or(closed as f64).min(closed as f64);
        ensure!(end > start as f64, "No completed GOP survived");
        self.finish_at(end)?;

        // A pin can disappear during the durable write. Check the job afresh
        // and use the same format for both the prefix and any missing parts.
        let segments = self.pin_format(run)?;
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
        if run.join(INIT).is_file() {
            pin_file(run, &self.dir, INIT)?;
        }
        Ok(Segments::on_disk(&self.dir))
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
    if final_path.is_file() {
        return Ok((final_path, kind.into()));
    }
    // Both segment formats retain one clock across cuts.
    let segments = Segments::on_disk(job);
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
    let mut probe = media_command(&tools.join(clipp_protocol::media::executable("ffprobe")));
    probe
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name:format=duration",
            "-of",
            "json",
        ])
        .arg(&temp_path);
    let output = invoke(&mut probe, "Recording probe", Duration::from_secs(30))
        .map_err(anyhow::Error::msg)?;
    let info: serde_json::Value =
        serde_json::from_slice(&output).context("Probing completed capture")?;
    let length: f64 = info["format"]["duration"]
        .as_str()
        .context("Missing recorded duration")?
        .parse()?;
    ensure!(
        matches!(
            (segments, info["streams"][0]["codec_name"].as_str()),
            (Segments::Transport, Some("h264")) | (Segments::Fragmented, Some("hevc" | "av1"))
        ) && length > 0.
            && length + 1. >= duration,
        "Incomplete encoded capture; saved segments are retained"
    );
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
    fs::rename(temp_path, &final_path)?;
    Ok((final_path, kind.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(segment_end(&run)?, 9);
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
        let closed = segment_end(&job.dir)?.max(segment_end(&run)?);
        fs::remove_file(job.dir.join(part))?;
        job.finish_recovery(&run, closed)?;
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
