mod publication;

use super::available_space;
use crate::media_process::{invoke, media_command, mp4_metadata};
use anyhow::{Context, Result, ensure};
use clipp_protocol::media::file_input;
use publication::Output;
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
        ensure!(
            init.is_file() && init.len() > 0,
            "Invalid recording decoder configuration"
        );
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
    scan_segments(dir, segments, |_, _| Ok(()))
}

fn scan_segments(
    dir: &Path,
    segments: Segments,
    mut visit: impl FnMut(u32, &fs::DirEntry) -> Result<()>,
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
                visit(n, &entry)?;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output: Option<Output>,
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
                .output
                .as_ref()
                .is_none_or(|o| intent.end.is_some() && o.bytes > 0)
            && intent
                .end
                .is_none_or(|t| t.is_finite() && t > intent.start as f64 && t <= u32::MAX as f64),
        "Invalid capture intent"
    );
    Ok(intent)
}
fn segment_size(path: &Path) -> Result<u64> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && meta.len() > 0,
        "Invalid or empty recording segment"
    );
    Ok(meta.len())
}

fn verify_pin(source: &Path, pin: &Path) -> Result<()> {
    let bytes = segment_size(source)?;
    let meta = fs::symlink_metadata(pin)?;
    ensure!(
        meta.is_file() && meta.len() == bytes,
        "Recording pin size differs from run"
    );
    ensure!(
        same_file::is_same_file(source, pin)? || same_contents(pin, &meta, source)?,
        "Recording pin differs from run"
    );
    Ok(())
}

fn pin_file(run: &Path, job: &Path, name: &str) -> Result<()> {
    let dest = job.join(name);
    if let Some(meta) = optional_metadata(&dest)? {
        ensure!(meta.is_file(), "Invalid recording pin");
        if meta.len() > 0 {
            return Ok(());
        }
    }
    let src = run.join(name);
    let bytes = segment_size(&src)?;
    if fs::hard_link(&src, &dest).is_err() {
        // Repair an empty pin or copy on filesystems without hard links.
        // Keep the old entry in place until the copy is complete.
        let tmp = job.join("link.tmp");
        ensure!(
            fs::copy(src, &tmp)? == bytes,
            "Incomplete recording segment"
        );
        fs::rename(tmp, dest)?;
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
            output: None,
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
        let run_meta = optional_metadata(run)?;
        if let Some(meta) = &run_meta {
            ensure!(meta.is_dir(), "Invalid recording run directory");
            if Segments::on_disk(run)? == Segments::Fragmented {
                segments = Segments::Fragmented;
            }
        }
        if self.intent.output.is_some() {
            // Cleanup may already have removed pins that aged out of the run.
            // The worker must verify the MP4 or remux the full original range.
            self.next = self.intent.end.context("Missing recording end")?.ceil() as u32;
        } else {
            let mut closed = segment_end(&self.dir, segments)?;
            if run_meta.is_some() {
                closed = closed.max(segment_end(run, segments)?);
            }
            self.finish_recovery(run, closed, segments)?;
        }
        if run_meta.is_some() {
            // Only the retained part of the run can overlap the job. Do not
            // look up every pin in a long recording or touch live capture.
            let check = |name: &str| {
                if self.intent.output.is_some() {
                    // Keep the surviving source even if the MP4 check fails.
                    pin_file(run, &self.dir, name)?;
                }
                verify_pin(&run.join(name), &self.dir.join(name))
            };
            if segments == Segments::Fragmented && optional_metadata(&run.join(INIT))?.is_some() {
                check(INIT)?;
            }
            scan_segments(run, segments, |n, _| {
                if (self.intent.start..self.next).contains(&n) {
                    check(&segments.part(n))?;
                }
                Ok(())
            })?;
        }
        Ok(())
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
                && entry.metadata().is_ok_and(|m| m.is_file() && m.len() > 0)
            {
                *slot = true;
            }
            Ok(())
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
    let mut spec = read_intent(job)?;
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
    publication::finish(
        job,
        tools,
        &final_path,
        &mut spec,
        kind == "session",
        |spec| remux(job, tools, media, free, spec, duration),
    )
    .context("Cannot verify or publish recording. Saved segments are retained")?;
    Ok((final_path, kind.into()))
}

fn remux(
    job: &Path,
    tools: &Path,
    media: &Path,
    free: u64,
    spec: &Intent,
    duration: f64,
) -> Result<(tempfile::TempPath, f64)> {
    let segments = Segments::on_disk(job)?;
    let stem = job.file_name().unwrap().to_string_lossy();
    // Both segment formats retain one clock across cuts.
    let fragmented = segments == Segments::Fragmented;
    let version = if fragmented { 7 } else { 3 };
    let mut list = BufWriter::new(fs::File::create(job.join("inputs.m3u8"))?);
    writeln!(
        list,
        "#EXTM3U\n#EXT-X-VERSION:{version}\n#EXT-X-TARGETDURATION:1\n#EXT-X-PLAYLIST-TYPE:VOD"
    )?;
    let count = spec.end.context("Missing recording end")?.ceil() as u32;
    let mut bytes = 0u64;
    if fragmented {
        writeln!(list, "#EXT-X-MAP:URI=\"{INIT}\"")?;
        bytes = segment_size(&job.join(INIT))?;
    }
    for i in spec.start..count {
        let name = segments.part(i);
        bytes += segment_size(&job.join(&name))?;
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
        "-xerror",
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
    let length = probe_recording(tools, &temp_path, segments, duration)?;
    Ok((tempfile::TempPath::try_from_path(temp_path)?, length))
}

fn probe_recording(tools: &Path, path: &Path, segments: Segments, duration: f64) -> Result<f64> {
    let mut probe = media_command(&tools.join(clipp_protocol::media::executable("ffprobe")));
    probe.args([
        "-v",
        "error",
        "-select_streams",
        "V:0",
        "-show_entries",
        "stream=codec_name:format=duration",
        "-of",
        "json",
    ]);
    file_input(&mut probe, path, "mov");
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
        ) && length.is_finite()
            && length > 0.
            && length + 1. >= duration,
        "Incomplete encoded capture; saved segments are retained"
    );
    Ok(length)
}

// Compare independent copies in bounded chunks. Propagate read errors so a
// failed lookup can't be mistaken for an ordinary change of container.
fn same_contents(path: &Path, original: &fs::Metadata, reference: &Path) -> Result<bool> {
    let mut expected = fs::File::open(reference)?;
    let mut remaining = expected.metadata()?.len();
    if remaining != original.len() {
        return Ok(false);
    }
    let mut actual = fs::File::open(path)?;
    let mut left = vec![0; 64 * 1024];
    let mut right = vec![0; left.len()];
    while remaining > 0 {
        let n = remaining.min(left.len() as u64) as usize;
        expected.read_exact(&mut left[..n])?;
        actual.read_exact(&mut right[..n])?;
        if left[..n] != right[..n] {
            return Ok(false);
        }
        remaining -= n as u64;
    }
    let current = fs::symlink_metadata(path)?;
    ensure!(
        current.is_file()
            && current.len() == original.len()
            && current.modified()? == original.modified()?,
        "Recording changed during verification"
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_tools() -> Result<PathBuf> {
        #[cfg(windows)]
        return Ok(Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/media")
            .canonicalize()?);
        #[cfg(not(windows))]
        crate::media_process::media_dir()
    }

    fn fixture(tools: &Path, job: &Job, args: &str) -> Result<()> {
        let mut command = media_command(&tools.join(clipp_protocol::media::executable("ffmpeg")));
        command
            .current_dir(&job.dir)
            .args(["-nostdin", "-v", "error", "-filter_threads", "1"])
            .args(args.split_ascii_whitespace());
        invoke(
            &mut command,
            "Generating recording fixture",
            Duration::from_secs(30),
        )
        .map_err(anyhow::Error::msg)?;
        Ok(())
    }

    fn encoded_session(
        media: &Path,
        tools: &Path,
        codec: &str,
        start: u32,
        duration: f64,
    ) -> Result<Job> {
        let mut job = Job::create(
            media,
            "Session",
            id(),
            start,
            Some(start as f64 + duration),
            Some("Fixture".into()),
        )?;
        job.bookmark(start as f64 + 1.)?;
        let encoder = match codec {
            "libx265" => "-x265-params pools=none:log-level=error",
            "libaom-av1" => "-cpu-used 8 -lag-in-frames 0",
            _ => "",
        };
        let segments = if codec == "libx264" {
            "-hls_segment_filename p%09d.ts"
        } else {
            "-hls_segment_type fmp4 -hls_segment_filename p%09d.m4s"
        };
        fixture(
            tools,
            &job,
            &format!(
                "-f lavfi -i testsrc2=s=128x72:r=30:d=3 -f lavfi -i sine=r=48000:d=3 \
                 -c:v {codec} -bf 0 -g 30 -threads 1 {encoder} -c:a aac \
                 -f hls -hls_time 1 -start_number {start} {segments} fixture.m3u8"
            ),
        )?;
        Ok(job)
    }

    #[test]
    fn publication_conflicts_leave_the_recording_and_saved_marks_alone() -> Result<()> {
        let root = tempfile::tempdir()?;
        let media = root.path();
        let mut job = Job::create(media, "Session", id(), 0, Some(3.), None)?;
        job.bookmark(1.)?;
        let path = media
            .join(job.dir.file_name().unwrap())
            .with_extension("mp4");
        let sidecar = path.with_extension("bookmarks.json");
        let checkpoint = job.dir.join("intent.new");
        fs::create_dir(&checkpoint)?;
        for race in [false, true] {
            let mut intent = read_intent(&job.dir)?;
            let result = publication::finish(&job.dir, media, &path, &mut intent, true, |_| {
                let temp = tempfile::NamedTempFile::new_in(media)?.into_temp_path();
                fs::write(&temp, b"completed export")?;
                if race {
                    fs::write(&path, b"competing file")?;
                }
                Ok((temp, 3.))
            });
            assert!(result.is_err());
            assert!(!sidecar.exists());
            let saved = read_intent(&job.dir)?;
            assert_eq!(saved.timestamps_ms, [1000]);
            assert_eq!(saved.output.is_some(), race);
            if race {
                assert_eq!(fs::read(&path)?, b"competing file");
            } else {
                assert!(!path.exists());
                fs::remove_dir(&checkpoint)?;
            }
        }
        Ok(())
    }

    #[test]
    #[cfg_attr(windows, ignore = "requires scripts/fetch-media.ps1")]
    fn legacy_retry_checks_packets_and_restores_missing_marks() -> Result<()> {
        let tools = fixture_tools()?;
        let root = tempfile::tempdir()?;
        let media = root.path();
        let job = encoded_session(media, &tools, "libx264", 0, 2.75)?;
        let (path, _) = export(&job.dir, &tools, media)?;
        let sidecar = path.with_extension("bookmarks.json");
        let marks = fs::read(&sidecar)?;
        fs::remove_file(&sidecar)?;
        // A pre-checkpoint recorder could have used a different MP4 muxer.
        persist(&job.dir, &job.intent)?;
        fs::rename(&path, job.dir.join("original.mp4"))?;
        fixture(
            &tools,
            &job,
            "-i original.mp4 -map 0 -c copy -metadata title=old old.mp4",
        )?;
        let original = fs::read(job.dir.join("old.mp4"))?;
        assert_ne!(original, fs::read(job.dir.join("original.mp4"))?);
        fs::write(&path, &original)?;
        assert!(export_with_capacity(&job.dir, &tools, media, 0).is_err());
        assert!(!sidecar.exists());
        export(&job.dir, &tools, media)?;
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(fs::read(&sidecar)?, marks);
        fs::remove_file(&sidecar)?;
        fixture(&tools, &job, "-i original.mp4 -an -c copy silent.mp4")?;
        let mut damaged = original;
        damaged[4096..4608].fill(0);
        for conflict in [damaged, fs::read(job.dir.join("silent.mp4"))?] {
            fs::write(&path, &conflict)?;
            assert!(export(&job.dir, &tools, media).is_err());
            assert_eq!(fs::read(&path)?, conflict);
            assert!(!sidecar.exists());
            assert_eq!(read_intent(&job.dir)?.timestamps_ms, [1000]);
        }
        Ok(())
    }

    #[test]
    #[cfg_attr(windows, ignore = "requires scripts/fetch-media.ps1")]
    fn existing_recording_retry_detects_changed_video_payload_with_intact_index() -> Result<()> {
        let tools = fixture_tools()?;
        let root = tempfile::tempdir()?;
        let media = root.path();
        let job = Job::create(media, "Session", id(), 7, Some(9.75), None)?;
        fixture(
            &tools,
            &job,
            "-f lavfi -i testsrc2=s=64x48:r=12:d=3 -threads 1 -c:v libx264 -bf 0 -g 12 \
             -f hls -hls_time 1 -start_number 7 -hls_segment_filename p%09d.ts fixture.m3u8",
        )?;
        let (path, _) = export(&job.dir, &tools, media)?;
        let mut damaged = fs::read(&path)?;
        let offset = 4096.min(damaged.len() - 512);
        damaged[offset..offset + 512].fill(0);
        fs::write(&path, &damaged)?;
        assert!(export(&job.dir, &tools, media).is_err());
        assert_eq!(fs::read(path)?, damaged);
        Ok(())
    }

    #[test]
    #[cfg_attr(windows, ignore = "requires scripts/fetch-media.ps1")]
    fn existing_recording_retry_accepts_fractional_cuts_with_audio() -> Result<()> {
        let tools = fixture_tools()?;
        for codec in ["libx264", "libx265", "libaom-av1"] {
            let root = tempfile::tempdir()?;
            let media = root.path();
            let job = encoded_session(media, &tools, codec, 0, 2.010)?;
            let (path, kind) = export(&job.dir, &tools, media)?;
            let original = fs::read(&path)?;
            // Cleanup can be interrupted after removing some of the pins.
            let run = media.join(&job.intent.run);
            let segments = Segments::on_disk(&job.dir)?;
            let last = segments.part(2);
            if codec == "libx265" {
                // A live run can still contain the tail when cleanup stops.
                fs::create_dir(&run)?;
                fs::copy(job.dir.join(INIT), run.join(INIT))?;
                fs::rename(job.dir.join(&last), run.join(&last))?;
            }
            fs::remove_file(job.dir.join(segments.part(0)))?;
            let mut retry = Job::load(job.dir)?;
            retry.recover(&run)?;
            assert!(retry.ready());
            assert!(retry.dir.join(&last).is_file());
            assert_eq!(
                export_with_capacity(&retry.dir, &media.join("missing-tools"), media, 0)?,
                (path.clone(), kind)
            );
            assert_eq!(fs::read(&path)?, original);
            fs::remove_file(&path)?;
            assert!(export(&retry.dir, &tools, media).is_err());
            assert!(!path.exists());
            assert_eq!(read_intent(&retry.dir)?.end, Some(2.010));
        }
        Ok(())
    }

    #[test]
    #[cfg_attr(windows, ignore = "requires scripts/fetch-media.ps1")]
    fn existing_recording_retry_checks_the_video_and_preserves_conflicts() -> Result<()> {
        let tools = fixture_tools()?;
        let root = tempfile::tempdir()?;
        let media = root.path();
        let job = encoded_session(media, &tools, "libx264", 7, 2.75)?;
        let (path, kind) = export(&job.dir, &tools, media)?;
        let intact = fs::read(&path)?;
        let bookmarks = path.with_extension("bookmarks.json");
        let marks = fs::read(&bookmarks)?;
        fs::remove_file(&bookmarks)?;
        export(&job.dir, &tools, media)?;
        assert_eq!(fs::read(&bookmarks)?, marks);
        // An older recorder could leave a matching sidecar before publishing the MP4.
        fs::remove_file(&path)?;
        export(&job.dir, &tools, media)?;
        assert_eq!(fs::read(&path)?, intact);
        fs::write(&bookmarks, b"preserve edited bookmarks")?;
        let retry = || export(&job.dir, &tools, media);
        assert_eq!(
            export_with_capacity(&job.dir, &media.join("missing-tools"), media, 0)?.0,
            path
        );
        assert_eq!(fs::read(&path)?, intact);
        assert_eq!(retry()?, (path.clone(), kind));
        assert_eq!(fs::read(&path)?, intact);
        assert_eq!(fs::read(&bookmarks)?, b"preserve edited bookmarks");

        fs::write(job.dir.join("original.mp4"), &intact)?;
        fixture(&tools, &job, "-i original.mp4 -an -c copy silent.mp4")?;
        fixture(&tools, &job, "-i original.mp4 -t 1 -c copy short.mp4")?;
        fixture(
            &tools,
            &job,
            "-i original.mp4 -c:v mpeg4 -threads 1 wrong.mp4",
        )?;
        fixture(
            &tools,
            &job,
            "-f lavfi -i color=blue:s=128x72:r=30:d=2.2 -c:v libx264 -threads 1 other.mp4",
        )?;
        for (case, conflict) in [
            ("different recording", fs::read(job.dir.join("other.mp4"))?),
            ("missing audio", fs::read(job.dir.join("silent.mp4"))?),
            ("malformed", b"invalid MP4".to_vec()),
            ("short", fs::read(job.dir.join("short.mp4"))?),
            ("wrong codec", fs::read(job.dir.join("wrong.mp4"))?),
            ("last byte", intact[..intact.len() - 1].to_vec()),
            ("truncated", intact[..intact.len() / 2].to_vec()),
        ] {
            fs::write(&path, &conflict)?;
            assert!(retry().is_err(), "accepted {case}");
            assert_eq!(fs::read(&path)?, conflict);
            assert_eq!(fs::read(&bookmarks)?, b"preserve edited bookmarks");
            assert!(job.dir.join("p000000009.ts").is_file());
        }
        fs::remove_file(&path)?;
        assert!(retry().is_err());
        assert_eq!(fs::read(&bookmarks)?, b"preserve edited bookmarks");
        assert!(!path.exists());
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
            output: None,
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
        assert!(format!("{err:#}").contains("Insufficient free space"));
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
