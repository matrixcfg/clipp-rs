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
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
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

#[cfg(target_os = "linux")]
pub(super) fn writer_lease(run: &Path) -> Result<fs::File> {
    let file = fs::File::create_new(run.join("writer.lock"))?;
    file.try_lock()?;
    Ok(file)
}

#[cfg(target_os = "linux")]
pub(super) fn wait_for_writer(run: &Path, deadline: Instant) -> Result<()> {
    use rustix::fs::OFlags;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let path = run.join("writer.lock");
    let Some(meta) = optional_metadata(&path)? else {
        return Ok(()); // Runs from older recorders have no lease.
    };
    ensure!(
        meta.is_file() && meta.len() == 0,
        "Invalid recording writer lease"
    );
    let file = fs::File::options()
        .read(true)
        .write(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(&path)?;
    while let Err(e) = file.try_lock() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !matches!(e, fs::TryLockError::WouldBlock) || remaining.is_zero() {
            return Err(e).context("Waiting for the previous recording to finish");
        }
        std::thread::sleep(remaining.min(Duration::from_millis(20)));
    }
    let locked = file.metadata()?;
    let current = fs::symlink_metadata(path)?;
    ensure!(
        (meta.dev(), meta.ino()) == (locked.dev(), locked.ino())
            && (locked.dev(), locked.ino()) == (current.dev(), current.ino())
            && current.len() == 0,
        "Recording writer lease changed"
    );
    Ok(())
}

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

    pub fn advance(self, dir: &Path, closed: &mut u32) -> Result<()> {
        while let Some(meta) = optional_metadata(&dir.join(self.part(*closed)))? {
            ensure!(
                meta.is_file() && meta.len() > 0,
                "Invalid or empty recording segment"
            );
            *closed += 1;
        }
        Ok(())
    }
}
pub(super) fn managed_job(name: &str) -> bool {
    name.strip_prefix("Clip-")
        .or_else(|| name.strip_prefix("Session-"))
        .is_some_and(valid_id)
}

// Only a freshly created private directory has a known-empty destination
// for an ordinary rename, even when RENAME_NOREPLACE is unavailable.
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(false).create(path)
}

pub(super) const RETIRED: &str = ".retired-";

// Keep the receipt outside the tree being removed. Even if cleanup has
// already removed intent.json, the original job name is free for indexing.
pub(super) fn retire(job: &Path) -> Result<PathBuf> {
    let name = job
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| managed_job(n))
        .context("Invalid recording job")?;
    ensure!(
        fs::symlink_metadata(job)?.is_dir(),
        "Invalid recording directory"
    );
    let root = job.with_file_name(format!("{RETIRED}{}", id()));
    create_private_dir(&root)?;
    let receipt = root.join("published");
    let mut file = fs::File::create_new(&receipt)?;
    let result = file
        .write_all(name.as_bytes())
        .and_then(|_| file.sync_all());
    drop(file);
    if let Err(error) = result.and_then(|_| fs::rename(job, root.join(name))) {
        // A failed move never authorizes deleting a competing directory.
        let _ = fs::remove_file(receipt);
        let _ = fs::remove_dir(root);
        return Err(error.into());
    }
    Ok(root)
}

pub(super) fn cleanup_retired(
    root: &Path,
    remove: fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind::InvalidData};
    let receipt = root.join("published");
    if !fs::symlink_metadata(root)?.is_dir() {
        return Err(Error::new(
            InvalidData,
            "Unknown recording cleanup directory",
        ));
    }
    let Some(meta) = optional_metadata(&receipt)? else {
        // A matching directory name alone is not proof of ownership.
        return Ok(());
    };
    if !meta.is_file() || meta.len() > 64 + "Session-".len() as u64 {
        return Err(Error::new(InvalidData, "Invalid recording cleanup receipt"));
    }
    let name = fs::read_to_string(&receipt)?;
    if !managed_job(&name) {
        return Err(Error::new(InvalidData, "Invalid recording cleanup receipt"));
    }
    let pins = root.join(name);
    if let Some(meta) = optional_metadata(&pins)? {
        if !meta.is_dir() {
            return Err(Error::new(
                InvalidData,
                "Invalid retired recording directory",
            ));
        }
        // Cleanup may already have removed the intent. If it survived,
        // leave unreadable journals and links alone.
        if let Some(intent) = optional_metadata(&pins.join("intent.json"))?
            && (!intent.is_file() || read_intent(&pins).is_err())
        {
            return Err(Error::new(InvalidData, "Invalid retired recording intent"));
        }
        remove(&pins)?;
    }
    fs::remove_file(receipt)?;
    fs::remove_dir(root)
}

pub(super) fn segment_end(dir: &Path, segments: Segments) -> Result<u32> {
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    audio_tracks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mix: Option<clipp_protocol::mixer::RecordedMix>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game: Option<String>,
    pub run: String,
    pub start: u32,
    pub end: Option<f64>,
    #[serde(default)]
    pub timestamps_ms: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output: Option<Output>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    bookmarks_published: bool,
}

pub(super) struct Job {
    pub dir: PathBuf,
    pub intent: Intent,
    pub next: u32,
    pub failed: bool,
}

fn stage_intent(dir: &Path, intent: &Intent) -> Result<PathBuf> {
    let tmp = dir.join("intent.new");
    let mut f = fs::File::create(&tmp)?;
    f.write_all(&serde_json::to_vec(intent)?)?;
    f.sync_all()?;
    Ok(tmp)
}

fn persist(dir: &Path, intent: &Intent) -> Result<()> {
    fs::rename(stage_intent(dir, intent)?, dir.join("intent.json"))?;
    Ok(())
}

fn publish_job(dir: &Path, write_intent: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    // Recovery must treat every managed name as a possible save, even if
    // its journal is unreadable. Keep the first checkpoint private until ready.
    let stage = dir.with_file_name(format!(".creating-{}", id()));
    create_private_dir(&stage)?;
    let mut journal = "intent.new";
    let result = write_intent(&stage).and_then(|()| {
        journal = "intent.json";
        #[cfg(windows)]
        crate::storage::publish_new(&stage, dir)?;
        #[cfg(unix)]
        publish_directory(&stage, dir, crate::storage::rename_exclusive)?;
        Ok(())
    });
    if result.is_err() {
        // Never sweep unexpected entries or touch a competing destination.
        let _ = fs::remove_file(stage.join(journal));
        let _ = fs::remove_dir(stage);
    }
    result
}

#[cfg(unix)]
fn publish_directory(
    stage: &Path,
    dir: &Path,
    rename: impl FnOnce(&Path, &Path) -> rustix::io::Result<()>,
) -> std::io::Result<()> {
    use crate::storage::on_unsupported;
    // The journal itself is already synced. Some mounts cannot sync directories.
    on_unsupported(rustix::fs::fsync(fs::File::open(stage)?), || Ok(()))?;
    on_unsupported(rename(stage, dir), || {
        // Directories cannot be hard-linked. Reserve the final name exclusively
        // before moving the synced file. A crash between these two calls can
        // leave an empty job, which recovery must continue to protect.
        create_private_dir(dir)?;
        if let Err(e) = fs::rename(stage.join("intent.json"), dir.join("intent.json")) {
            let _ = fs::remove_dir(dir);
            return Err(e);
        }
        let _ = fs::remove_dir(stage);
        Ok(())
    })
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
            && intent
                .mix
                .as_ref()
                .is_none_or(|m| m.valid(intent.audio_tracks.len()))
            && intent.audio_tracks.len() <= clipp_protocol::MAX_AUDIO_TRACKS
            && intent
                .audio_tracks
                .iter()
                .all(|name| clipp_protocol::mixer::valid_track_name(name))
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
    #[cfg(test)]
    pub fn create(
        base: &Path,
        kind: &str,
        run: String,
        start: u32,
        end: Option<f64>,
        game: Option<String>,
    ) -> Result<Self> {
        Self::with_audio(base, kind, run, start, end, game, Default::default())
    }

    pub fn with_audio(
        base: &Path,
        kind: &str,
        run: String,
        start: u32,
        end: Option<f64>,
        game: Option<String>,
        audio: super::tracks::Audio,
    ) -> Result<Self> {
        let dir = base.join(format!("{kind}-{}", id()));
        let intent = Intent {
            audio_tracks: audio.names,
            mix: audio.mix,
            game,
            run,
            start,
            end,
            timestamps_ms: Vec::new(),
            output: None,
            bookmarks_published: false,
        };
        publish_job(&dir, |stage| persist(stage, &intent))?;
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
    pub fn recover(&mut self, run: &Path, _writer_deadline: Instant) -> Result<()> {
        // Resolve both locations before persisting a possibly shorter end.
        // Either copy of init.mp4 identifies fragments in both directories.
        let mut segments = Segments::on_disk(&self.dir)?;
        let run_meta = optional_metadata(run)?;
        if let Some(meta) = &run_meta {
            ensure!(meta.is_dir(), "Invalid recording run directory");
            #[cfg(target_os = "linux")]
            wait_for_writer(run, _writer_deadline)?;
            if Segments::on_disk(run)? == Segments::Fragmented {
                segments = Segments::Fragmented;
            }
        }
        if self.intent.output.is_some() {
            // Cleanup may already have removed pins that aged out of the run.
            // The worker must verify the MP4 or remux the full original range.
            self.next = self.intent.end.context("Missing recording end")?.ceil() as u32;
            if run_meta.is_some() {
                self.check_run(run, segments)?;
            }
        } else {
            let mut closed = segment_end(&self.dir, segments)?;
            if run_meta.is_some() {
                closed = closed.max(segment_end(run, segments)?);
            }
            self.finish_recovery(run, closed, segments, run_meta.is_some())?;
        }
        Ok(())
    }

    // Visit only the retained run, never every pin of a long recording.
    fn check_run(&self, run: &Path, segments: Segments) -> Result<u32> {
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
        })
    }

    fn finish_recovery(
        &mut self,
        run: &Path,
        closed: u32,
        segments: Segments,
        has_run: bool,
    ) -> Result<()> {
        // Keep the original open session or requested cutoff on disk until
        // the overlap scan confirms that no more of that interval arrived.
        let requested = self.intent.end.unwrap_or(f64::INFINITY);
        let mut end = requested.min(closed as f64);
        ensure!(end > self.intent.start as f64, "No completed GOP survived");
        for _ in 0..2 {
            self.intent.end = Some(end);
            let pending = stage_intent(&self.dir, &self.intent)?;
            self.restore_pins(run, segments, end.ceil() as u32)?;
            if has_run {
                let latest = requested.min(self.check_run(run, segments)? as f64);
                if latest > end {
                    end = latest;
                    continue;
                }
            }
            fs::rename(pending, self.dir.join("intent.json"))?;
            return Ok(());
        }
        anyhow::bail!("Recording segments are still being published")
    }

    fn restore_pins(&mut self, run: &Path, segments: Segments, limit: u32) -> Result<()> {
        // A pin can disappear during the durable write. Check the job afresh
        // and use the same format for both the prefix and any missing parts.
        if segments == Segments::Fragmented {
            pin_file(run, &self.dir, INIT)?;
        }
        // Entries can arrive in any order. Cap the cache at one day of
        // one-second segments, regardless of the highest index on disk.
        let start = self.intent.start;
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

        self.next = if scan.is_ok() {
            start + pinned.iter().take_while(|&&present| present).count() as u32
        } else {
            start
        };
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
    export_with_capacity(job, tools, media, available_space(media)?)
}

fn partial_path(job: &Path, media: &Path) -> PathBuf {
    media.join(format!(
        ".{}.partial",
        job.file_name().unwrap().to_string_lossy()
    ))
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
        |spec, target| remux(job, tools, target, free, spec, duration),
    )
    .context("Cannot verify or publish recording. Saved segments are retained")?;
    Ok((final_path, kind.into()))
}

fn remux(
    job: &Path,
    tools: &Path,
    target: &Path,
    free: u64,
    spec: &Intent,
    duration: f64,
) -> Result<Recording> {
    let segments = Segments::on_disk(job)?;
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
    // Older intents predate track names and always used the same ordering.
    let legacy = ["Recording mix", "System and applications", "Microphone"].map(String::from);
    let names = if spec.audio_tracks.is_empty() {
        &legacy[..]
    } else {
        remux.args(["-disposition:a", "0", "-disposition:a:0", "default"]);
        &spec.audio_tracks
    };
    for (i, name) in names.iter().enumerate() {
        remux.args([format!("-metadata:s:a:{i}"), format!("handler_name={name}")]);
    }
    mp4_metadata(&mut remux, spec.game.as_deref(), spec.mix.as_ref());
    remux.args(["-f", "mp4"]).arg(target);
    // Scale the deadline for long sessions on slow local drives.
    let deadline = Duration::from_secs(60 + bytes / (1024 * 1024));
    invoke(&mut remux, "Recording remux", deadline).map_err(anyhow::Error::msg)?;
    let recording = probe_recording(tools, target, segments, duration)?;
    ensure!(
        (spec.audio_tracks.is_empty() || recording.audio_tracks == spec.audio_tracks)
            && recording.mix == spec.mix,
        "Incomplete audio tracks; saved segments are retained"
    );
    Ok(recording)
}

struct Recording {
    mix: Option<clipp_protocol::mixer::RecordedMix>,
    audio_tracks: Vec<String>,
    seconds: f64,
    frames: Option<u64>,
    start: Option<f64>,
}

fn probe_recording(
    tools: &Path,
    path: &Path,
    segments: Segments,
    duration: f64,
) -> Result<Recording> {
    let mut probe = media_command(&tools.join(clipp_protocol::media::executable("ffprobe")));
    probe.args([
        "-v",
        "error",
        "-show_entries",
        "stream=codec_type,codec_name,nb_frames,start_time:stream_tags=handler_name:stream_disposition=default:format=duration:format_tags=clipp_mix_v1",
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
    let streams = info["streams"]
        .as_array()
        .context("Missing recorded streams")?;
    let video = &streams[0];
    let audio_tracks = streams
        .iter()
        .filter(|s| s["codec_type"] == "audio")
        .enumerate()
        .map(|(i, s)| {
            ensure!(
                s["codec_name"] == "aac" && s["disposition"]["default"] == u8::from(i == 0),
                "Unexpected recorded audio format or default track"
            );
            Ok(s["tags"]["handler_name"]
                .as_str()
                .unwrap_or_default()
                .to_owned())
        })
        .collect::<Result<_>>()?;
    Ok(Recording {
        mix: info["format"]["tags"]["clipp_mix_v1"]
            .as_str()
            .map(serde_json::from_str)
            .transpose()?,
        audio_tracks,
        seconds: length,
        frames: video["nb_frames"].as_str().and_then(|s| s.parse().ok()),
        start: video["start_time"].as_str().and_then(|s| s.parse().ok()),
    })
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
    use crate::capture::Capture;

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
        let seconds = duration.ceil();
        fixture(
            tools,
            &job,
            &format!(
                "-f lavfi -i testsrc2=s=128x72:r=30:d={seconds} -f lavfi -i sine=r=48000:d={seconds} \
                 -c:v {codec} -bf 0 -g 30 -threads 1 {encoder} -c:a aac \
                 -f hls -hls_time 1 -start_number {start} {segments} fixture.m3u8"
            ),
        )?;
        Ok(job)
    }

    fn spooled_session(root: &Path, tools: &Path, duration: f64) -> Result<(PathBuf, Job)> {
        let media = root.join("media");
        let jobs = root.join("spool/jobs");
        fs::create_dir_all(&jobs)?;
        fs::create_dir(&media)?;
        let job = encoded_session(&jobs, tools, "libx264", 0, duration)?;
        Ok((media, job))
    }

    fn recover(root: &Path, tools: &Path) -> Result<Capture> {
        let mut capture = Capture::new(root.to_owned(), tools.to_owned())?;
        capture.stop()?;
        Ok(capture)
    }

    #[test]
    fn retirement_never_replaces_an_entry_or_sweeps_unrecognized_jobs() -> Result<()> {
        let root = tempfile::tempdir()?;
        let jobs = root.path().join("spool/jobs");
        fs::create_dir_all(&jobs)?;
        let active = jobs.join("Session-a-b-c");
        let unrelated = jobs.join(".retired-a-b-c");
        let invalid = unrelated.join("Clip-d-e-f");
        fs::create_dir_all(&invalid)?;
        fs::create_dir(&active)?;
        fs::write(active.join("intent.json"), b"{")?;
        fs::write(invalid.join("intent.json"), b"{")?;
        assert!(create_private_dir(&unrelated).is_err());
        let empty = jobs.join("empty");
        create_private_dir(&empty)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(empty.metadata()?.permissions().mode() & 0o777, 0o700);
        }
        for marker in [None, Some("../Session-a-b-c"), Some("Clip-d-e-f")] {
            if let Some(contents) = marker {
                fs::write(unrelated.join("published"), contents)?;
            }
            let mut capture = crate::capture::Capture::new(root.path().into(), root.path().into())?;
            capture.stop()?;
            assert!(capture.check_update_exports(true).is_err());
            assert_eq!(fs::read(active.join("intent.json"))?, b"{");
            assert_eq!(fs::read(invalid.join("intent.json"))?, b"{");
            assert!(empty.is_dir());
        }
        Ok(())
    }

    #[test]
    fn restart_reclaims_an_empty_reservation_without_writing_through_links() -> Result<()> {
        let tools = fixture_tools()?;
        let root = tempfile::tempdir()?;
        let (media, job) = spooled_session(root.path(), &tools, 2.75)?;
        let partial = partial_path(&job.dir, &media);
        let path = media
            .join(job.dir.file_name().unwrap())
            .with_extension("mp4");
        let empty = root.path().join("empty");
        fs::File::create_new(&empty)?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&empty, &partial)?;
            assert!(export(&job.dir, &tools, &media).is_err());
            assert!(partial.is_symlink());
            assert!(!path.exists());
            fs::remove_file(&partial)?;
        }
        // A crash immediately after create_new leaves no bytes to verify.
        fs::hard_link(&empty, &partial)?;
        let capture = recover(root.path(), &tools)?;
        capture.check_update_exports(true)?;
        assert_eq!(fs::metadata(empty)?.len(), 0);
        assert!(!job.dir.exists() && !partial.exists());
        assert_eq!(fs::read_dir(&media)?.count(), 2);
        let video = probe_recording(&tools, &path, Segments::Transport, 2.75)?;
        assert!((video.seconds - 2.75).abs() < 0.1);
        assert_eq!(
            fs::read(path.with_extension("bookmarks.json"))?,
            br#"{"timestamps_ms":[1000]}"#
        );
        Ok(())
    }

    fn displaced_partial(media: &Path) -> Result<Vec<u8>> {
        for entry in fs::read_dir(media)? {
            let previous = entry?.path().join("previous");
            if previous.is_file() {
                return Ok(fs::read(previous)?);
            }
        }
        anyhow::bail!("Missing interrupted partial")
    }

    #[test]
    fn restart_recovers_intact_pins_after_an_interrupted_remux() -> Result<()> {
        let tools = fixture_tools()?;
        let root = tempfile::tempdir()?;
        let (media, job) = spooled_session(root.path(), &tools, 2.75)?;
        let partial = partial_path(&job.dir, &media);
        // Stop an older export after it wrote media but before MP4 finalization.
        let mut writer = media_command(&tools.join(clipp_protocol::media::executable("ffmpeg")))
            .current_dir(&job.dir)
            .args(["-nostdin", "-v", "error", "-re", "-i", "fixture.m3u8"])
            .args([
                "-c",
                "copy",
                "-movflags",
                "+faststart",
                "-flush_packets",
                "1",
                "-f",
                "mp4",
            ])
            .arg(&partial)
            .spawn()?;
        for _ in 0..500 {
            if writer.try_wait()?.is_some()
                || fs::File::open(&partial)
                    .and_then(|f| f.metadata())
                    .is_ok_and(|m| m.len() > 512)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        writer.kill()?;
        assert!(!writer.wait()?.success());
        let interrupted = fs::read(&partial)?;
        assert!(interrupted.len() > 512);
        assert!(export_with_capacity(&job.dir, &tools, &media, 0).is_err());
        assert_eq!(fs::read(&partial)?, interrupted);
        assert!(read_intent(&job.dir)?.output.is_none());
        let capture = recover(root.path(), &tools)?;
        capture.check_update_exports(true)?;
        assert!(!job.dir.exists() && !partial.exists());
        assert_eq!(displaced_partial(&media)?, interrupted);
        let path = media
            .join(job.dir.file_name().unwrap())
            .with_extension("mp4");
        let video = probe_recording(&tools, &path, Segments::Transport, 2.75)?;
        assert!((video.seconds - 2.75).abs() < 0.1);
        assert_eq!(
            fs::read(path.with_extension("bookmarks.json"))?,
            br#"{"timestamps_ms":[1000]}"#
        );
        Ok(())
    }

    #[test]
    fn verified_recording_is_visible_when_pin_cleanup_is_interrupted() -> Result<()> {
        let tools = fixture_tools()?;
        for remove_intent in [true, false] {
            let root = tempfile::tempdir()?;
            let jobs = root.path().join("spool/jobs");
            fs::create_dir_all(&jobs)?;
            let job = encoded_session(&jobs, &tools, "libx264", 0, 2.75)?;
            let id = job.dir.file_name().unwrap().to_str().unwrap();
            let mut capture = crate::capture::Capture::new(root.path().to_owned(), tools.clone())?;
            capture.start_export(
                export,
                if remove_intent {
                    |dir| {
                        fs::remove_file(dir.join("intent.json"))?;
                        Err(std::io::Error::other("cleanup interrupted"))
                    }
                } else {
                    |_| Err(std::io::Error::other("cleanup interrupted"))
                },
            );
            capture.stop()?;
            assert!(matches!(capture.poll().as_slice(),
                [crate::capture::CaptureEvent::Completed { .. }, crate::capture::CaptureEvent::Error(message)]
                if message.contains("cleanup interrupted")));
            capture.check_update_exports(true)?;
            let retired = fs::read_dir(&jobs)?.next().unwrap()?.path().join(id);
            assert_eq!(retired.join("intent.json").exists(), !remove_intent);
            assert!(retired.join("p000000002.ts").is_file());
            drop(capture);
            // The library scan can run first, before capture retries cleanup.
            let library = crate::storage::Library::open(
                root.path().to_owned(),
                tools.join(clipp_protocol::media::executable("ffmpeg")),
                tools.join(clipp_protocol::media::executable("ffprobe")),
            )
            .unwrap();
            library.recover().unwrap();
            assert_eq!(library.detail(id).unwrap().bookmarks_ms, [1000]);
            assert!(!job.dir.exists());
            let mut restart = recover(root.path(), &tools)?;
            restart.check_update_exports(true)?;
            assert!(restart.poll().is_empty());
            assert_eq!(fs::read_dir(&jobs)?.count(), 0);
            assert!(library.detail(id).unwrap().path.is_file());
        }
        Ok(())
    }

    #[test]
    fn interrupted_publication_preserves_the_uncheckpointed_partial_and_marks() -> Result<()> {
        let tools = fixture_tools()?;
        let root = tempfile::tempdir()?;
        let media = root.path();
        let mut job = encoded_session(media, &tools, "libx264", 0, 5.)?;
        job.bookmark(4.5)?;
        let (path, _) = export(&job.dir, &tools, media)?;
        let partial = partial_path(&job.dir, media);
        let sidecar = path.with_extension("bookmarks.json");
        let complete = fs::read(&path)?;
        let marks = fs::read(&sidecar)?;
        fs::remove_file(&sidecar)?;
        fs::rename(&path, &partial)?;
        // Interrupted after FFmpeg finished, before the checkpoint write.
        persist(&job.dir, &job.intent)?;
        let tail = job.dir.join("p000000004.ts");
        let good = fs::read(&tail)?;
        fs::write(&tail, b"x")?;
        for (dir, free) in [
            (&tools, 0),
            (&media.join("missing-tools"), u64::MAX),
            (&tools, u64::MAX),
        ] {
            assert!(export_with_capacity(&job.dir, dir, media, free).is_err());
            assert_eq!(fs::read(&partial)?, complete);
            assert!(!path.exists() && !sidecar.exists());
            let saved = read_intent(&job.dir)?;
            assert!(saved.output.is_none());
            assert_eq!(saved.timestamps_ms, [1000, 4500]);
        }
        fs::write(tail, good)?;
        fs::write(&path, b"unrelated")?;
        assert!(export(&job.dir, &tools, media).is_err());
        assert_eq!(fs::read(&partial)?, complete);
        assert_eq!(fs::read(&path)?, b"unrelated");
        fs::remove_file(&path)?;
        export(&job.dir, &tools, media)?;
        assert_eq!(fs::read(&path)?, complete);
        assert_eq!(fs::read(&sidecar)?, marks);
        assert!(!partial.exists());
        Ok(())
    }

    #[test]
    fn legacy_fragmented_recordings_require_equivalent_partial_seek_points() -> Result<()> {
        let tools = fixture_tools()?;
        for codec in ["libx265", "libaom-av1"] {
            let root = tempfile::tempdir()?;
            let media = root.path();
            let job = encoded_session(media, &tools, codec, 0, 2.75)?;
            let (path, _) = export(&job.dir, &tools, media)?;
            persist(&job.dir, &job.intent)?;
            let partial = partial_path(&job.dir, media);
            fs::rename(&path, &partial)?;
            let mut original = fs::read(&partial)?;
            // A harmless metadata change forces comparison of the actual streams.
            let game = original.windows(7).position(|p| p == b"Fixture").unwrap();
            original[game..game + 7].copy_from_slice(b"Earlier");
            let mut damaged = original.clone();
            let index = damaged.windows(4).position(|p| p == b"stss").unwrap();
            damaged[index..index + 4].copy_from_slice(b"free");
            fs::write(&partial, &damaged)?;
            assert!(export(&job.dir, &tools, media).is_err());
            assert_eq!(fs::read(&partial)?, damaged);
            assert!(!path.exists());
            fs::write(&partial, &original)?;
            export(&job.dir, &tools, media)?;
            assert_eq!(fs::read(path)?, original);
        }
        Ok(())
    }

    #[test]
    fn interrupted_publication_preserves_the_checkpointed_partial_and_marks() -> Result<()> {
        let tools = fixture_tools()?;
        let root = tempfile::tempdir()?;
        let media = root.path();
        let mut job = encoded_session(media, &tools, "libx264", 0, 5.)?;
        job.bookmark(4.5)?;
        let (path, _) = export(&job.dir, &tools, media)?;
        let sidecar = path.with_extension("bookmarks.json");
        let partial = partial_path(&job.dir, media);
        let complete = fs::read(&path)?;
        let marks = fs::read(&sidecar)?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&marks)?["timestamps_ms"],
            serde_json::json!([1000, 4500])
        );
        fs::remove_file(&sidecar)?;
        fs::rename(&path, &partial)?;
        fs::write(job.dir.join("p000000004.ts"), b"x")?;
        fs::write(&path, b"unrelated")?;
        assert!(export(&job.dir, &tools, media).is_err());
        assert_eq!(fs::read(&partial)?, complete);
        assert_eq!(fs::read(&path)?, b"unrelated");
        fs::remove_file(&path)?;
        fs::write(&partial, b"unexpected")?;
        assert!(export(&job.dir, &tools, media).is_err());
        assert_eq!(fs::read(&partial)?, b"unexpected");
        fs::remove_file(&partial)?;
        // A shorter remux must not replace the only evidence of the original.
        assert!(export(&job.dir, &tools, media).is_err());
        assert!(!path.exists());
        fs::write(&partial, &complete)?;
        export(&job.dir, &media.join("missing-tools"), media)?;
        assert_eq!(fs::read(&path)?, complete);
        assert_eq!(fs::read(sidecar)?, marks);
        assert!(!partial.exists());
        Ok(())
    }

    #[test]
    fn competing_bookmarks_cannot_consume_the_journal_on_restart() -> Result<()> {
        let tools = fixture_tools()?;
        let root = tempfile::tempdir()?;
        let (media, job) = spooled_session(root.path(), &tools, 2.75)?;
        let (path, _) = export(&job.dir, &tools, &media)?;
        let sidecar = path.with_extension("bookmarks.json");
        let intent = job.dir.join("intent.json");
        // Restore the state after MP4 publication but before confirming the marks.
        let mut pending: serde_json::Value = serde_json::from_slice(&fs::read(&intent)?)?;
        pending
            .as_object_mut()
            .unwrap()
            .remove("bookmarks_published");
        fs::write(&intent, serde_json::to_vec(&pending)?)?;
        for conflict in [b"".as_slice(), br#"{"timestamps_ms":[33]}"#] {
            fs::write(&sidecar, conflict)?;
            let capture = recover(root.path(), &tools)?;
            assert!(capture.check_update_exports(true).is_err());
            assert_eq!(fs::read(&sidecar)?, conflict);
            assert_eq!(read_intent(&job.dir)?.timestamps_ms, [1000]);
        }
        fs::remove_file(&sidecar)?;
        export(&job.dir, &tools, &media)?;
        assert_eq!(fs::read(&sidecar)?, br#"{"timestamps_ms":[1000]}"#);
        // The confirmation survived, but the library would drop some or all marks.
        let empty = br#"{"timestamps_ms":[]}"#;
        let mut oversized = empty.to_vec();
        oversized.resize(90_000, b' ');
        let excessive = serde_json::to_vec(&serde_json::json!({"timestamps_ms":vec![1; 4097]}))?;
        for damaged in [
            b"{".as_slice(),
            b"[[]]",
            br#"{"timestamps_ms":[-1]}"#,
            br#"{"timestamps_ms":[1000,9000]}"#,
            &oversized,
            &excessive,
        ] {
            fs::write(&sidecar, damaged)?;
            let capture = recover(root.path(), &tools)?;
            assert!(capture.check_update_exports(true).is_err());
            assert_eq!(fs::read(&sidecar)?, damaged);
            assert_eq!(read_intent(&job.dir)?.timestamps_ms, [1000]);
        }
        fs::write(&sidecar, empty)?;
        export(&job.dir, &tools, &media)?;
        assert_eq!(fs::read(&sidecar)?, empty);
        fs::write(&sidecar, br#"{"timestamps_ms":[33]}"#)?;
        let capture = recover(root.path(), &tools)?;
        capture.check_update_exports(true)?;
        assert!(!job.dir.exists());
        assert_eq!(fs::read(sidecar)?, br#"{"timestamps_ms":[33]}"#);
        Ok(())
    }

    #[test]
    fn startup_budget_spares_a_competing_recording_until_capture_verifies_it() -> Result<()> {
        let tools = fixture_tools()?;
        let root = tempfile::tempdir()?;
        let media = root.path().join("media");
        let jobs = root.path().join("spool/jobs");
        fs::create_dir_all(&jobs)?;
        let library = crate::storage::Library::open(
            root.path().to_owned(),
            tools.join(clipp_protocol::media::executable("ffmpeg")),
            tools.join(clipp_protocol::media::executable("ffprobe")),
        )
        .unwrap();
        let job = encoded_session(&jobs, &tools, "libx264", 0, 2.75)?;
        let (path, _) = export(&job.dir, &tools, &media)?;
        let original = fs::read(&path)?;
        let sidecar = path.with_extension("bookmarks.json");
        let marks = fs::read(&sidecar)?;
        let other = encoded_session(&jobs, &tools, "libx264", 0, 1.)?;
        let (replacement, _) = export(&other.dir, &tools, &media)?;
        let competing = fs::read(&replacement)?;
        fs::write(&path, &competing)?;
        fs::write(&sidecar, br#"{"timestamps_ms":[33]}"#)?;
        // The verified job was retired but its pins still need cleanup.
        let retired = retire(&other.dir)?;
        let newest = replacement.file_stem().unwrap().to_str().unwrap();
        let id = path.file_stem().unwrap().to_str().unwrap();
        // A crash can leave a complete MP4 under an unclaimed work name.
        let (_, work) = tempfile::NamedTempFile::new_in(&media)?.keep()?;
        fs::write(&work, &original)?;
        // The library scan can run before capture recovery. Simulate a full
        // budget in SQLite without allocating a gigabyte of test media.
        library.recover().unwrap();
        assert_eq!(library.list(false, 0, 2).unwrap().len(), 1);
        let db = rusqlite::Connection::open(root.path().join("library.sqlite3"))?;
        assert_eq!(
            db.execute("UPDATE clips SET bytes=1073741824 WHERE id=?1", [newest])?,
            1
        );
        library.enforce_budget(1, newest).unwrap();
        assert_eq!(fs::read(&path)?, competing);
        assert_eq!(fs::read(&sidecar)?, br#"{"timestamps_ms":[33]}"#);
        assert!(library.detail(id).is_err());
        let restart = || recover(root.path(), &tools);
        assert!(restart()?.check_update_exports(true).is_err());
        assert!(!retired.exists());
        assert!(library.detail(newest).unwrap().path.is_file());
        assert_eq!(fs::read(&path)?, competing);
        assert_eq!(read_intent(&job.dir)?.timestamps_ms, [1000]);
        assert_eq!(fs::read(&work)?, original);
        fs::write(&path, original)?;
        fs::write(&sidecar, marks)?;
        restart()?.check_update_exports(true)?;
        library.recover().unwrap();
        assert_eq!(library.detail(id).unwrap().bookmarks_ms, [1000]);
        library.enforce_budget(1, newest).unwrap();
        assert!(!path.exists() && !sidecar.exists());
        Ok(())
    }

    #[test]
    fn remux_uses_fresh_work_and_preserves_a_replaced_partial() -> Result<()> {
        let competing = b"\0\0\0\x10ftypisom\0\0\0\0\0\0\0\x08free\0\0\0\0mdatanother writer";
        for reserved in [false, true] {
            let root = tempfile::tempdir()?;
            let media = root.path();
            let jobs = tempfile::tempdir()?;
            let job = Job::create(jobs.path(), "Clip", id(), 0, Some(3.), None)?;
            let path = media
                .join(job.dir.file_name().unwrap())
                .with_extension("mp4");
            let partial = partial_path(&job.dir, media);
            if reserved {
                fs::File::create_new(&partial)?;
            }
            let attempt = |race: bool| -> Result<()> {
                let mut intent = read_intent(&job.dir)?;
                publication::finish(&job.dir, media, &path, &mut intent, false, |_, work| {
                    assert_eq!(work.parent(), Some(media));
                    assert!(work.is_file() && work.extension().is_none());
                    fs::write(work, b"recording")?;
                    if race {
                        fs::write(&partial, competing)?;
                    }
                    Ok(Recording {
                        audio_tracks: vec![],
                        mix: None,
                        seconds: 3.,
                        frames: None,
                        start: None,
                    })
                })
            };
            assert!(attempt(true).is_err());
            assert_eq!(fs::read(&partial)?, competing);
            assert!(!path.exists() && read_intent(&job.dir)?.output.is_none());
            attempt(false)?;
            cleanup_retired(&retire(&job.dir)?, |dir| fs::remove_dir_all(dir))?;
            assert!(!job.dir.exists() && !partial.exists());
            assert_eq!(fs::read(&path)?, b"recording");
            assert_eq!(displaced_partial(media)?, competing);
        }
        Ok(())
    }

    #[test]
    fn publication_conflicts_leave_the_recording_and_saved_marks_alone() -> Result<()> {
        let root = tempfile::tempdir()?;
        let media = root.path();
        let jobs = tempfile::tempdir()?;
        let mut job = Job::create(jobs.path(), "Session", id(), 0, Some(3.), None)?;
        job.bookmark(1.)?;
        let path = media
            .join(job.dir.file_name().unwrap())
            .with_extension("mp4");
        let sidecar = path.with_extension("bookmarks.json");
        let checkpoint = job.dir.join("intent.new");
        fs::create_dir(&checkpoint)?;
        for race in [false, true] {
            let mut intent = read_intent(&job.dir)?;
            let result =
                publication::finish(&job.dir, media, &path, &mut intent, true, |_, temp| {
                    // The second attempt remuxes a reference for the saved partial.
                    assert_eq!(temp.parent(), Some(media));
                    assert!(temp.is_file() && temp.extension().is_none());
                    fs::write(temp, b"completed export")?;
                    if race {
                        fs::write(&path, b"competing file")?;
                    }
                    Ok(Recording {
                        audio_tracks: vec![],
                        mix: None,
                        seconds: 3.,
                        frames: None,
                        start: None,
                    })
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
                assert_eq!(
                    fs::read(partial_path(&job.dir, media))?,
                    b"completed export"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn legacy_retry_preserves_pins_and_marks_when_only_the_seek_index_is_damaged() -> Result<()> {
        let tools = fixture_tools()?;
        let root = tempfile::tempdir()?;
        let (media, mut job) = spooled_session(root.path(), &tools, 5.)?;
        job.bookmark(4.5)?;
        let (path, _) = export(&job.dir, &tools, &media)?;
        persist(&job.dir, &job.intent)?;
        let sidecar = path.with_extension("bookmarks.json");
        fs::remove_file(&sidecar)?;

        // Change only the container index, leaving all 150 samples intact.
        let original = fs::read(&path)?;
        let index = original
            .windows(4)
            .position(|b| b == b"stss")
            .context("Missing fixture stss")?;
        let entries = index + 12;
        let mut missing = original.clone();
        missing[index..index + 4].copy_from_slice(b"free");
        let mut shifted = original.clone();
        let mut zero_based = original.clone();
        for (i, sample) in [1u32, 31, 61, 91, 121].into_iter().enumerate() {
            let pos = entries + 4 * i;
            assert_eq!(original[pos..pos + 4], sample.to_be_bytes());
            zero_based[pos..pos + 4].copy_from_slice(&(sample - 1).to_be_bytes());
        }
        shifted[entries + 16..entries + 20].copy_from_slice(&122u32.to_be_bytes());
        let restart = || recover(root.path(), &tools);
        for damaged in [missing, shifted, zero_based] {
            fs::write(&path, &damaged)?;
            assert!(restart()?.check_update_exports(true).is_err());
            assert_eq!(fs::read(&path)?, damaged);
            assert!(!sidecar.exists());
            assert!(job.dir.join("p000000004.ts").is_file());
            assert_eq!(read_intent(&job.dir)?.timestamps_ms, [1000, 4500]);
        }
        fs::write(&path, &original)?;
        restart()?.check_update_exports(true)?;
        assert!(!job.dir.exists());
        assert_eq!(fs::read(sidecar)?, br#"{"timestamps_ms":[1000,4500]}"#);
        Ok(())
    }

    #[test]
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
            retry.recover(&run, Instant::now())?;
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
        let edited = br#"{"timestamps_ms":[31]}"#;
        fs::write(&bookmarks, edited)?;
        let retry = || export(&job.dir, &tools, media);
        assert_eq!(
            export_with_capacity(&job.dir, &media.join("missing-tools"), media, 0)?.0,
            path
        );
        assert_eq!(fs::read(&path)?, intact);
        assert_eq!(retry()?, (path.clone(), kind));
        assert_eq!(fs::read(&path)?, intact);
        assert_eq!(fs::read(&bookmarks)?, edited);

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
            assert_eq!(fs::read(&bookmarks)?, edited);
            assert!(job.dir.join("p000000009.ts").is_file());
        }
        fs::remove_file(&path)?;
        assert!(retry().is_err());
        assert_eq!(fs::read(&bookmarks)?, edited);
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

    #[cfg(target_os = "linux")]
    #[test]
    fn job_creation_first_appears_under_an_unmanaged_name() -> Result<()> {
        use rustix::fs::inotify::{self, CreateFlags, Reader, WatchFlags};

        let jobs = tempfile::tempdir()?;
        let events = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)?;
        inotify::add_watch(&events, jobs.path(), WatchFlags::CREATE)?;
        Job::create(jobs.path(), "Session", id(), 4, None, None)?;

        // Inspect the first mkdir without racing the writer or waiting for events.
        let mut buf = [std::mem::MaybeUninit::uninit(); 512];
        let mut reader = Reader::new(events, &mut buf);
        assert!(!managed_job(reader.next()?.file_name().unwrap().to_str()?));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn only_unsupported_directory_renames_reserve_a_fresh_job() -> Result<()> {
        use rustix::io::Errno;

        let root = tempfile::tempdir()?;
        let stage = root.path().join("stage");
        let dir = root.path().join("Session-a-b-c");
        create_private_dir(&stage)?;
        let publish = |error| publish_directory(&stage, &dir, |_, _| Err(error));

        // A failed journal move must release only the empty reservation.
        let err = publish(Errno::INVAL).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(!dir.exists());
        let intent: Intent = serde_json::from_str(r#"{"run":"1-2-3","start":4,"end":null}"#)?;
        persist(&stage, &intent)?;
        for error in [Errno::EXIST, Errno::ACCESS, Errno::PERM, Errno::IO] {
            let err = publish(error).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(error.raw_os_error()));
            assert!(!dir.exists());
        }
        fs::create_dir(&dir)?;
        let err = publish(Errno::NOTSUP).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        fs::remove_dir(&dir)?;
        publish(Errno::INVAL)?;
        assert!(!stage.exists());
        assert_eq!(Job::load(dir)?.intent.start, 4);
        Ok(())
    }

    #[test]
    fn failed_initial_intent_does_not_block_updates_or_run_cleanup() -> Result<()> {
        let root = tempfile::tempdir()?;
        let jobs = root.path().join("spool/jobs");
        let run = root.path().join("spool/runs/1-2-3");
        fs::create_dir_all(&jobs)?;
        fs::create_dir_all(&run)?;
        let dir = jobs.join("Session-a-b-c");
        let intent: Intent = serde_json::from_str(r#"{"run":"1-2-3","start":0,"end":null}"#)?;
        let mut blocked = PathBuf::new();
        let result = publish_job(&dir, |stage| {
            assert!(!dir.exists());
            // Block the first rename after the journal has been synced.
            blocked = stage.join("intent.json");
            fs::create_dir(&blocked)?;
            persist(stage, &intent)
        });
        assert!(result.is_err());
        let capture = crate::capture::Capture::new(root.path().into(), root.path().into())?;
        assert!(!run.exists());
        capture.check_update_exports(false)?;
        capture.check_update_exports(true)?;
        assert!(!dir.exists());
        assert!(blocked.is_dir());
        Ok(())
    }

    #[test]
    fn initial_intent_cannot_replace_a_competing_job() -> Result<()> {
        let root = tempfile::tempdir()?;
        let jobs = root.path().join("spool/jobs");
        fs::create_dir_all(&jobs)?;
        let dir = jobs.join("Clip-a-b-c");
        let job = Job::create(&jobs, "Clip", id(), 4, Some(4.5), None)?;
        fs::write(job.dir.join(Segments::Transport.part(4)), b"pinned")?;
        let result = publish_job(&dir, |stage| {
            persist(stage, &job.intent)?;
            fs::create_dir(&dir)?;
            Ok(())
        });
        assert!(result.is_err());
        assert!(fs::read_dir(&dir)?.next().is_none());
        assert_eq!(fs::read_dir(&jobs)?.count(), 2);

        // A legacy writer interrupted in the managed directory still needs protection.
        fs::write(dir.join("intent.new"), b"{")?;
        let capture = crate::capture::Capture::new(root.path().into(), root.path().into())?;
        assert!(capture.jobs[0].ready());
        assert_eq!(capture.jobs[0].dir, job.dir);
        assert_eq!(capture.jobs[0].intent.end, Some(4.5));
        assert!(capture.check_update_exports(false).is_err());
        assert_eq!(fs::read(dir.join("intent.new"))?, b"{");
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
        let parent = tempfile::tempdir()?;
        let dir = parent.path();
        let path = dir.join("intent.json");
        let mut bytes = br#"{"run":"1-2-3","start":0,"end":2}"#.to_vec();
        bytes.resize(128 * 1024, b' ');
        fs::write(&path, &bytes)?;
        let mut intent = read_intent(dir)?;
        bytes.push(b' ');
        fs::write(&path, bytes)?;
        assert!(read_intent(dir).is_err());
        intent.timestamps_ms = vec![0; 4097];
        fs::write(path, serde_json::to_vec(&intent)?)?;
        assert!(read_intent(dir).is_err());
        parent.close().map_err(Into::into)
    }

    #[test]
    fn four_replay_lengths_remux_from_one_run_after_recovery() -> Result<()> {
        let root = tempfile::tempdir()?;
        let tools = fixture_tools()?;
        let dir = root.path();
        let source = Job::create(dir, "Session", id(), 0, None, None)?;
        fixture(
            &tools,
            &source,
            "-f lavfi -i testsrc2=s=32x32:r=2:d=603 -c:v libx264 -bf 0 -g 2 -threads 1 \
             -f hls -hls_time 1 -hls_segment_filename p%09d.ts fixture.m3u8",
        )?;
        let run = &source.dir;
        let end = segment_end(run, Segments::Transport)?;
        assert_eq!(end, 603);
        for seconds in [30, 127, 300, 600] {
            let mut job = Job::create(
                dir,
                "Clip",
                source.intent.run.clone(),
                end - seconds,
                Some(end.into()),
                None,
            )?;
            // Restart with only the first part of this save pinned.
            job.pin(run, end - 2)?;
            let mut recovered = Job::load(job.dir)?;
            recovered.recover(run, Instant::now())?;
            assert!(recovered.ready());
            let (path, _) = export(&recovered.dir, &tools, dir)?;
            let recording = probe_recording(&tools, &path, Segments::Transport, seconds.into())?;
            assert!((recording.seconds - f64::from(seconds)).abs() < 0.01);
            assert_eq!(recording.frames, Some(u64::from(seconds) * 2));
        }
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
        saved.recover(&run, Instant::now())?;
        assert!(saved.ready());
        assert_eq!(fs::read(saved.dir.join(INIT))?, b"decoder configuration");
        let _ = export_with_capacity(&saved.dir, parent.path(), parent.path(), 0).unwrap_err();
        let list = fs::read_to_string(saved.dir.join("inputs.m3u8"))?;
        assert!(list.contains("#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1.0,\np000000008.m4s"));
        Ok(())
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn encoder_holds_the_run_lease_until_it_drains() -> Result<()> {
        let root = tempfile::tempdir()?;
        let run = root.path();
        let mut child = media_command(&fixture_tools()?.join("ffmpeg"))
            .args([
                "-v",
                "error",
                "-f",
                "rawvideo",
                "-pixel_format",
                "gray",
                "-video_size",
                "2x2",
                "-i",
                "pipe:0",
                "-f",
                "null",
                "-",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(writer_lease(run)?)
            .spawn()?;
        let lease = fs::File::open(run.join("writer.lock"))?;
        assert!(matches!(
            lease.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        child.stdin.take().unwrap().write_all(&[0; 4])?;
        wait_for_writer(run, Instant::now() + Duration::from_secs(4))?;
        assert!(child.wait()?.success());
        Ok(())
    }

    #[test]
    fn late_run_segment_respects_the_original_stop_request() -> Result<()> {
        for (requested, expected) in [(None, 5.), (Some(4.5), 4.5), (Some(3.75), 3.75)] {
            let parent = tempfile::tempdir()?;
            let run = parent.path().join("input");
            fs::create_dir(&run)?;
            let mut job = Job::create(parent.path(), "Session", id(), 0, requested, None)?;
            let segments = Segments::Transport;
            for n in 0..4 {
                fs::write(job.dir.join(segments.part(n)), b"pinned")?;
            }
            let closed = segment_end(&job.dir, segments)?.max(segment_end(&run, segments)?);
            if expected > 4. {
                // A failed second pass must not make the provisional cutoff durable.
                fs::write(run.join(segments.part(4)), b"")?;
                assert!(job.finish_recovery(&run, closed, segments, true).is_err());
                job = Job::load(job.dir)?;
                assert_eq!(job.intent.end, requested);
            }
            fs::write(run.join(segments.part(4)), b"late")?;
            job.finish_recovery(&run, closed, segments, true)?;
            assert!(job.ready());
            assert_eq!(read_intent(&job.dir)?.end, Some(expected));
            assert_eq!(job.dir.join(segments.part(4)).exists(), expected > 4.);
        }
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
        job.finish_recovery(&run, closed, segments, true)?;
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
        job.recover(&run, Instant::now())?;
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
        assert!(job.recover(&run, Instant::now()).is_err());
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
        assert!(job.recover(&run, Instant::now()).is_err());
        assert_eq!(job.next, 0);
        assert!(!job.ready());
        Ok(())
    }

    #[test]
    fn out_of_space_preserves_linked_gops_and_restartable_intent() -> Result<()> {
        let root = tempfile::tempdir()?;
        let parent = root.path();
        let run = parent.join("input");
        fs::create_dir(&run)?;
        fs::write(run.join(Segments::Transport.part(4)), b"encoded segment")?;
        let mut job = Job::create(parent, "Clip", id(), 4, Some(4.5), Some("Fixture".into()))?;
        job.pin(&run, 5)?;
        fs::remove_dir_all(run)?;
        let err = export_with_capacity(&job.dir, parent, parent, 1).unwrap_err();
        assert!(format!("{err:#}").contains("Insufficient free space"));
        assert_eq!(
            fs::read(job.dir.join(Segments::Transport.part(4)))?,
            b"encoded segment"
        );
        let saved = Job::load(job.dir.clone())?;
        assert_eq!(saved.intent.end, Some(4.5));
        assert_eq!(saved.intent.game.as_deref(), Some("Fixture"));
        assert!(
            !parent
                .join(format!(
                    "{}.mp4",
                    job.dir.file_name().unwrap().to_string_lossy()
                ))
                .exists()
        );
        root.close().map_err(Into::into)
    }
}
