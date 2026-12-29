pub(crate) mod games;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
mod progress;
mod recovery;
mod spool;
mod tracks;
#[cfg(windows)]
mod windows;
pub(crate) use platform::{
    Binding, GameFinder, Selector, WindowOffers, available_space, can_resume_auto_game,
    replay_policy, screenshot,
};
#[cfg(windows)]
use windows as platform;
#[cfg(windows)]
pub use windows::worker;

pub(crate) const FREE_SPACE_RESERVE: u64 = 256 << 20;

use crate::work::CopyRequest;
use anyhow::{Context, Result, bail, ensure};
use clipp_protocol::{Settings, Sources};
use games::tracking::{Detector, Timeline};
use platform::Encoder;
use serde_json::{Value, json};
use spool::{Job, Segments};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    thread,
    time::{Duration, Instant},
};

pub enum CaptureEvent {
    Completed {
        path: PathBuf,
        kind: String,
        copy: Option<Weak<CopyRequest>>,
    },
    Error(String),
}

impl Encoder {
    fn position(&self) -> f64 {
        self.progress.lock().unwrap().position()
    }

    fn message(&self) -> String {
        self.progress.lock().unwrap().message()
    }
}

struct Run {
    selector: Selector,
    audio_tracks: tracks::Audio,
    games: Timeline,
    id: String,
    dir: PathBuf,
    started: Instant,
    encoder: Encoder,
    segments: Segments,
    first: u32,
    closed: u32,
    retain: u32,
    disk_check: Instant,
    audio_game_check: Option<Instant>,
    last_frame: u64,
    last_frame_at: Instant,
}
impl Run {
    const MAX_PROGRESS_LEAD: f64 = 1.99;

    fn scan(&mut self) -> Result<()> {
        let frame = self.encoder.progress.lock().unwrap().frames;
        if self.last_frame != frame {
            self.last_frame = frame;
            self.last_frame_at = Instant::now();
        }
        self.segments.advance(&self.dir, &mut self.closed)
    }
    fn stalled(&self) -> bool {
        self.last_frame_at.elapsed() >= Duration::from_secs(2)
    }
    fn position(&self) -> f64 {
        // Audio interleaving can hold back several complete video segments.
        // Use the segment ceiling only for impossible progress (for example
        // a wall-clock jump in FFmpeg's input timestamps).
        let mut time = self.encoder.position();
        if time > self.started.elapsed().as_secs_f64() + Self::MAX_PROGRESS_LEAD {
            time = time.min(self.closed as f64 + Self::MAX_PROGRESS_LEAD);
        }
        time.max(self.closed.saturating_sub(1) as f64)
    }

    fn pin_and_prune(&mut self, jobs: &mut [Job]) -> Result<()> {
        for job in jobs
            .iter_mut()
            .filter(|j| !j.failed && j.intent.run == self.id && !j.ready())
        {
            job.pin(&self.dir, self.closed)?;
        }
        // Keep one extra GOP for the independently decodable beginning of the oldest replay.
        let first = self.closed.saturating_sub(self.retain + 1);
        while self.first < first {
            fs::remove_file(self.dir.join(self.segments.part(self.first)))?;
            self.first += 1;
        }
        Ok(())
    }

    fn requested_end(&mut self) -> f64 {
        // The confirmed prefix still supplies a lower bound if a lookup
        // fails. The next tick or final scan must retry before cleanup.
        let _ = self.scan();
        self.position()
    }
}
type Export = thread::JoinHandle<Result<(PathBuf, String, std::io::Result<()>)>>;
const MAX_JOBS: usize = 8;

pub(crate) struct CaptureState {
    pub active: bool,
    pub recording: bool,
    pub pending_exports: usize,
}

pub(crate) struct ReplayPolicy {
    pub pause_on_source_loss: bool,
    pub requires_grant: bool,
}

pub struct Capture {
    detector: Detector,
    spool: PathBuf,
    media: PathBuf,
    tools: PathBuf,
    run: Option<Run>,
    jobs: Vec<Job>,
    // Keep ownership through indexing. Replacing this invalidates even a queued copy.
    latest_copy: Option<(PathBuf, Arc<CopyRequest>)>,
    exporter: Option<(PathBuf, Export)>,
    events: Vec<CaptureEvent>,
}

impl Capture {
    pub fn sources(
        &self,
        offers: &WindowOffers,
        selected: Option<&Binding>,
        settings: &Settings,
    ) -> Result<Sources> {
        platform::sources(
            offers,
            selected,
            self.media.parent().context("Missing library root")?,
            settings,
        )
    }

    fn source(
        current: Option<Selector>,
        target: &str,
        selected: Option<&Binding>,
    ) -> Result<Selector> {
        if let Some(selector) = current {
            selector.check()?;
            return Ok(selector);
        }
        Selector::resolve(target, selected)
    }

    pub(crate) fn screenshot(
        &self,
        target: &str,
        selected: Option<&Binding>,
    ) -> Result<screenshot::Screenshot> {
        let source = Self::source(self.run.as_ref().map(|run| run.selector), target, selected)?;
        screenshot::prepare(source, self.run.as_ref().map(|run| &run.encoder))
    }

    pub fn new(root: PathBuf, tools: PathBuf) -> Result<Self> {
        let media = root.join("media");
        let spool = root.join("spool");
        fs::create_dir_all(&media)?;
        fs::create_dir_all(spool.join("jobs"))?;
        fs::create_dir_all(spool.join("runs"))?;
        let mut capture = Self {
            detector: Detector::new(root),
            spool,
            media,
            tools,
            run: None,
            jobs: vec![],
            latest_copy: None,
            exporter: None,
            events: vec![],
        };
        capture.recover()?;
        Ok(capture)
    }

    pub fn set_presets(&mut self, presets: &[clipp_protocol::GamePreset]) {
        self.detector.set_presets(presets);
    }

    pub fn set_replay_limit(&mut self, seconds: u32) {
        if let Some(run) = &mut self.run {
            // The next tick pins pending saves before pruning. A longer
            // buffer fills from the footage still available at run.first.
            run.retain = seconds;
        }
    }

    pub fn start_armed(
        &mut self,
        settings: &Settings,
        selected: Option<&Binding>,
        mode: clipp_protocol::GameMode,
    ) -> Result<()> {
        if mode == clipp_protocol::GameMode::Off {
            return Ok(());
        }
        self.start(settings, selected)?;
        if mode == clipp_protocol::GameMode::Session
            && let Err(error) = self.start_session()
        {
            self.stop_input()?;
            return Err(error);
        }
        Ok(())
    }

    pub fn active(&self) -> bool {
        self.run.is_some()
    }

    pub fn start(&mut self, settings: &Settings, selected: Option<&Binding>) -> Result<()> {
        ensure!(self.run.is_none(), "Capture is already active");
        settings.validate()?;
        let selector = Selector::resolve(&settings.target, selected)?;
        ensure!(
            available_space(&self.spool)? > FREE_SPACE_RESERVE,
            "Capture needs at least 256 MiB free"
        );
        let input = platform::prepare(&self.tools, selector, settings)?;
        let format = settings.encoding.unwrap_or_default().format;
        let mut failures = Vec::new();
        for name in platform::candidates(settings) {
            selector.check()?;
            let initial_exe = self.detector.sample(selector);
            let id = spool::id();
            let dir = self.spool.join("runs").join(&id);
            fs::create_dir(&dir)?;
            let initial_game = initial_exe
                .as_deref()
                .filter(|exe| self.detector.game(Some(exe)).is_some());
            let started = Instant::now();
            match Encoder::spawn(&dir, settings, &input, name, initial_game) {
                Ok(encoder) => {
                    let mut games = Timeline::default();
                    games.observe(0., initial_exe, 0., &self.detector);
                    self.run = Some(Run {
                        selector,
                        audio_tracks: tracks::audio(settings),
                        games,
                        id,
                        dir,
                        started,
                        encoder,
                        segments: Segments::for_codec(format.codec()),
                        first: 0,
                        closed: 0,
                        retain: settings.replay_buffer_seconds(),
                        disk_check: Instant::now(),
                        audio_game_check: (settings.desktop_audio
                            == clipp_protocol::APPLICATION_AUDIO
                            && settings
                                .preferences
                                .as_ref()
                                .is_some_and(|p| p.game_volume.is_some()))
                        .then(Instant::now),
                        last_frame: 0,
                        last_frame_at: Instant::now(),
                    });
                    return Ok(());
                }
                Err(e) => {
                    fs::remove_dir_all(dir)?;
                    let message = format!("{e:#}");
                    if platform::source_failure(&message) {
                        bail!("{message}");
                    }
                    failures.push(format!("{name}: {message}"));
                }
            }
        }
        bail!(
            "Unable to capture with the selected encoder. {}",
            failures.join(" | ")
        )
    }

    pub fn save(&mut self, seconds: u32, copy: bool) -> Result<()> {
        let request = copy.then(|| {
            self.latest_copy = None;
            CopyRequest::new(crate::clipboard::sequence())
        });
        let run = self.run.as_mut().context("Start replay capture first")?;
        ensure!(
            seconds > 0 && seconds <= run.retain,
            "Replay length exceeds the configured buffer"
        );
        ensure!(
            self.jobs.len() < MAX_JOBS,
            "Export queue is full; saved and failed export intents are retained"
        );
        let end = run.requested_end();
        ensure!(
            !run.stalled(),
            "The source has stopped delivering frames. Resume the selected window or select its display"
        );
        ensure!(end > 0.0, "Waiting for the first video frame");
        let start = ((end - seconds as f64).floor().max(0.) as u32).max(run.first);
        let job = Job::with_audio(
            &self.spool.join("jobs"),
            "Clip",
            run.id.clone(),
            start,
            Some(end),
            run.games.game_between(start as f64, end),
            run.audio_tracks.clone(),
        )?;
        if let Some(request) = request {
            self.latest_copy = Some((job.dir.clone(), request));
        }
        self.jobs.push(job);
        Ok(())
    }

    pub fn start_session(&mut self) -> Result<()> {
        ensure!(
            self.jobs.len() < MAX_JOBS,
            "Export queue is full; saved and failed export intents are retained"
        );
        let run = self
            .run
            .as_mut()
            .context("Start capture before recording a session")?;
        ensure!(
            !self
                .jobs
                .iter()
                .any(|j| !j.failed && j.intent.end.is_none()),
            "A session is already recording"
        );
        run.scan()?;
        ensure!(
            !run.stalled(),
            "The source has stopped delivering frames. Resume it before starting a session"
        );
        let start = (run.position().floor() as u32).max(run.first);
        run.selector.check()?;
        let exe = self.detector.sample(run.selector);
        self.jobs.push(Job::with_audio(
            &self.spool.join("jobs"),
            "Session",
            run.id.clone(),
            start,
            None,
            self.detector.game(exe.as_deref()).map(|g| g.name.clone()),
            run.audio_tracks.clone(),
        )?);
        Ok(())
    }

    pub fn stop_session(&mut self) -> Result<()> {
        let run = self.run.as_mut().context("Capture is stopped")?;
        let job = self
            .jobs
            .iter_mut()
            .find(|j| !j.failed && j.intent.end.is_none())
            .context("No recording session is active")?;
        job.finish_at(run.requested_end().max(job.intent.start as f64 + 0.001))
    }

    pub fn bookmark(&mut self) -> Result<()> {
        let run = self.run.as_mut().context("Capture is stopped")?;
        run.scan()?;
        ensure!(
            !run.stalled(),
            "The capture source is paused. Resume it before adding a bookmark"
        );
        let job = self
            .jobs
            .iter_mut()
            .find(|j| !j.failed && j.intent.end.is_none())
            .context("Start a full-session recording before adding a bookmark")?;
        job.bookmark(run.position())
    }

    fn finish_run(&mut self) -> Result<()> {
        let Some(mut run) = self.run.take() else {
            return Ok(());
        };
        // A source switch can start the next run before the next Discord update.
        #[cfg(target_os = "linux")]
        self.detector.end_run();
        let requested_end = run.requested_end();
        let stop = run.encoder.finish();
        drop(run.encoder);
        let scan = run.segments.advance(&run.dir, &mut run.closed);
        // Only a shortfall needs a directory walk. Check the retained run
        // once, never the history of pins in each session.
        let tail = std::cell::LazyCell::new(|| {
            scan.and_then(|_| spool::segment_end(&run.dir, run.segments))
        });
        let mut protect = false;
        for job in self.jobs.iter_mut().filter(|j| j.intent.run == run.id) {
            if job.failed {
                protect = true;
                continue;
            }
            // Ready jobs have pinned their entire range. The exporter may
            // already be removing their files while we finish the run.
            if job.ready() {
                continue;
            }
            let end = job.intent.end.unwrap_or(requested_end);
            let result = (|| -> Result<()> {
                // Recovery needs the fractional stop even if discovery or
                // pinning fails. Never replace an earlier explicit stop.
                if job.intent.end.is_none() && end > job.intent.start as f64 {
                    job.finish_at(end)?;
                }
                let mut closed = run.closed;
                if end > closed as f64 {
                    match &*tail {
                        Ok(last) => closed = closed.max(*last),
                        Err(e) => bail!("Checking final recording segments: {e:#}"),
                    }
                }
                ensure!(
                    end.min(closed as f64) > job.intent.start as f64,
                    "No completed video frames in the requested interval"
                );
                // A later segment beyond a gap forces pinning to retry the
                // gap before we can commit a shorter, unfinished tail.
                job.pin(&run.dir, closed)?;
                if end > closed as f64 {
                    job.finish_at(closed as f64)?;
                }
                Ok(())
            })();
            if let Err(e) = result {
                protect = true;
                job.failed = true;
                self.events.push(CaptureEvent::Error(e.to_string()));
            }
        }
        if !protect {
            fs::remove_dir_all(run.dir)?;
        }
        stop
    }

    fn tick(&mut self) -> Result<()> {
        let Some(run) = self.run.as_mut() else {
            return Ok(());
        };
        let dead = run.encoder.child.try_wait()?.is_some();
        let mut why = run.encoder.input_error();
        if dead && why.is_none() {
            why = Some(format!("Capture process exited. {}", run.encoder.message()));
        }
        if let Err(stale) = run.selector.check() {
            why = Some(stale.to_string());
        }
        if run.disk_check.elapsed() >= Duration::from_secs(2) {
            run.disk_check = Instant::now();
            if available_space(&run.dir)? < 192 << 20 {
                why = Some("Capture stopped because storage is nearly full".into());
            }
        }
        if let Some(reason) = why {
            self.events.push(CaptureEvent::Error(reason));
            return self.finish_run();
        }
        run.scan()?;
        if run.last_frame_at.elapsed() >= Duration::from_secs(3) {
            run.encoder.child.kill()?;
            self.events.push(CaptureEvent::Error("The encoder made no progress for three seconds. Capture stopped and completed segments were retained".into()));
            return self.finish_run();
        }
        let exe = self.detector.sample(run.selector);
        if let Some(next) = &mut run.audio_game_check
            && Instant::now() >= *next
        {
            let game = self
                .detector
                .status_game(Some(run.selector))
                .map(|(path, _)| path);
            run.encoder.set_audio_game(game);
            *next = Instant::now() + Duration::from_secs(1);
        }
        let game = self.detector.game(exe.as_deref());
        run.games
            .observe(run.position(), exe, run.first as f64, &self.detector);
        if let Some(game) = game
            && let Some(job) = self
                .jobs
                .iter_mut()
                .find(|job| !job.failed && job.intent.end.is_none() && job.intent.game.is_none())
        {
            job.remember_game(&game.name);
        }
        run.pin_and_prune(&mut self.jobs)
    }

    fn advance_exports(&mut self) {
        if self.exporter.as_ref().is_some_and(|(_, h)| h.is_finished()) {
            let (dir, handle) = self.exporter.take().unwrap();
            match handle
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Export worker stopped")))
            {
                Ok((path, kind, cleanup)) => {
                    let copy = self
                        .latest_copy
                        .as_ref()
                        .filter(|(job, _)| *job == dir)
                        .map(|(_, request)| Arc::downgrade(request));
                    self.events
                        .push(CaptureEvent::Completed { path, kind, copy });
                    self.jobs.retain(|j| j.dir != dir);
                    if let Err(e) = cleanup {
                        self.events.push(CaptureEvent::Error(format!(
                            "Cleaning completed export: {e}"
                        )));
                    }
                }
                Err(e) => {
                    if let Some(j) = self.jobs.iter_mut().find(|j| j.dir == dir) {
                        j.failed = true;
                    }
                    self.events
                        .push(CaptureEvent::Error(format!("Saving recording: {e:#}")));
                }
            }
        }
        self.start_export(spool::export, |dir| fs::remove_dir_all(dir));
    }

    fn start_export(
        &mut self,
        export: fn(&Path, &Path, &Path) -> Result<(PathBuf, String)>,
        cleanup: fn(&Path) -> std::io::Result<()>,
    ) {
        if self.exporter.is_none()
            && let Some(j) = self.jobs.iter().find(|j| j.ready())
        {
            let (dir, tools, media) = (j.dir.clone(), self.tools.clone(), self.media.clone());
            self.exporter = Some((
                dir.clone(),
                thread::spawn(move || {
                    let (path, kind) = export(&dir, &tools, &media)?;
                    // A failed rename leaves the active job intact for retry.
                    // Only the retired copy may be recursively removed.
                    let retired = spool::retire(&dir)?;
                    Ok((path, kind, spool::cleanup_retired(&retired, cleanup)))
                }),
            ));
        }
    }

    pub fn poll(&mut self) -> Vec<CaptureEvent> {
        if let Err(e) = self.tick() {
            self.events.push(CaptureEvent::Error(format!("{e:#}")));
            if let Err(e) = self.finish_run() {
                self.events.push(CaptureEvent::Error(format!("{e:#}")));
            }
        }
        self.advance_exports();
        std::mem::take(&mut self.events)
    }

    pub fn stop_input(&mut self) -> Result<()> {
        let result = self.finish_run();
        self.advance_exports();
        result
    }

    pub fn stop(&mut self) -> Result<()> {
        let result = self.stop_input();
        loop {
            self.advance_exports();
            if self.exporter.is_none() {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        result
    }

    pub fn check_update_exports(&self, drained: bool) -> Result<()> {
        ensure!(
            self.jobs.iter().all(|job| !drained && !job.failed),
            "A recording export still needs recovery. The update was stopped"
        );
        for entry in fs::read_dir(self.spool.join("jobs"))? {
            let entry = entry?;
            let path = entry.path();
            // The worker can remove this entry before file_type looks it up.
            // The drained check inspects any leftovers after the worker joins.
            if !drained && self.exporter.as_ref().is_some_and(|(dir, _)| *dir == path) {
                continue;
            }
            if spool::managed_job(&entry.file_name().to_string_lossy())
                && entry.file_type()?.is_dir()
            {
                ensure!(
                    !drained && self.jobs.iter().any(|job| job.dir == path),
                    "A saved recording still needs recovery. The update was stopped"
                );
            }
        }
        Ok(())
    }

    pub fn game_key(&mut self, settings: &Settings) -> Option<&games::GameKey> {
        let selector = self
            .run
            .as_ref()
            .filter(|_| {
                settings.discord_presence.unwrap_or(true) && settings.discord_game.unwrap_or(true)
            })
            .map(|run| run.selector);
        self.detector.presence_key(selector)
    }

    pub fn status_for_target(&mut self, target: &str, selected: Option<&Binding>) -> Value {
        let mut status = self.status();
        #[cfg(windows)]
        let games = true;
        #[cfg(target_os = "linux")]
        let games = !crate::linux::wayland();
        status["game_detection"] = games.into();
        let selector =
            Self::source(self.run.as_ref().map(|run| run.selector), target, selected).ok();
        if let Some((exe, game)) = self.detector.status_game(selector) {
            status["game_executable"] = json!(exe);
            status["game"] = json!(game.name);
            status["game_icon"] = json!(game.icon);
        }
        status
    }

    pub fn state(&self) -> CaptureState {
        let mut state = CaptureState {
            active: self.active(),
            recording: false,
            pending_exports: 0,
        };
        for job in self.jobs.iter().filter(|job| !job.failed) {
            if job.intent.end.is_some() {
                state.pending_exports += 1;
            } else {
                state.recording = state.active;
            }
        }
        state
    }

    fn status(&self) -> Value {
        let state = self.state();
        let mut status = json!({
            "active": state.active, "recording": state.recording, "jobs": state.pending_exports,
            "encoder": "", "frames": 0, "dropped_frames": 0, "duplicated_frames": 0,
            "buffered_seconds": 0,
        });
        if let Some(run) = &self.run {
            let stats = run.encoder.progress.lock().unwrap();
            status["encoder"] = run.encoder.name.clone().into();
            #[cfg(windows)]
            let backend = stats.backend.unwrap_or("unknown");
            #[cfg(not(windows))]
            let backend = platform::backend(run.selector);
            status["backend"] = backend.into();
            status["source_stalled"] = run.stalled().into();
            status["frames"] = stats.frames.into();
            status["dropped_frames"] = stats.dropped.into();
            status["duplicated_frames"] = stats.duplicated.into();
            status["buffered_seconds"] = (run.closed - run.first).min(run.retain).into();
            status["encoder_pid"] = run.encoder.child.id().into();
        }
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue_export(capture: &mut Capture) -> Result<PathBuf> {
        let run = spool::id();
        let input = capture.spool.join("runs").join(&run);
        fs::create_dir(&input)?;
        fs::write(input.join(Segments::Transport.part(0)), b"segment")?;
        let mut job = Job::create(&capture.spool.join("jobs"), "Clip", run, 0, Some(1.), None)?;
        job.pin(&input, 1)?;
        fs::remove_dir_all(input)?;
        let dir = job.dir.clone();
        capture.jobs.push(job);
        Ok(dir)
    }

    #[test]
    fn worker_removes_published_export_before_controller_collects_it() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut capture = Capture::new(root.path().into(), root.path().into())?;
        let dir = queue_export(&mut capture)?;
        capture.latest_copy = Some((dir.clone(), CopyRequest::new(Some(7))));
        let published = capture
            .media
            .join(dir.file_name().unwrap())
            .with_extension("mp4");
        capture.start_export(
            |dir, _, media| {
                let path = media.join(dir.file_name().unwrap()).with_extension("mp4");
                fs::write(&path, b"published")?;
                Ok((path, "clip".into()))
            },
            |dir| fs::remove_dir_all(dir),
        );
        let (_, worker) = capture.exporter.as_ref().unwrap();
        let start = Instant::now();
        while !worker.is_finished() {
            assert!(start.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!dir.exists());
        assert_eq!(capture.state().pending_exports, 1);
        capture.check_update_exports(false)?;
        assert!(capture.check_update_exports(true).is_err());
        capture.stop()?;
        capture.check_update_exports(true)?;
        let events = capture.poll();
        let [
            CaptureEvent::Completed {
                path,
                kind,
                copy: Some(copy),
            },
        ] = events.as_slice()
        else {
            panic!("missing completed copy request");
        };
        assert_eq!(path, &published);
        assert_eq!(kind, "clip");
        // Simulate the library worker waiting to index the first replay.
        assert!(CopyRequest::current(copy, Some(7)));
        assert!(!CopyRequest::current(copy, Some(8)));
        capture.latest_copy = Some((queue_export(&mut capture)?, CopyRequest::new(Some(7))));
        assert!(!CopyRequest::current(copy, Some(7)));
        assert_eq!(fs::read(published)?, b"published");
        Ok(())
    }

    #[test]
    fn invalid_published_export_keeps_the_recovered_job() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut capture = Capture::new(root.path().into(), root.path().into())?;
        let dir = queue_export(&mut capture)?;
        capture.latest_copy = Some((dir.clone(), CopyRequest::new(None)));
        let published = capture
            .media
            .join(dir.file_name().unwrap())
            .with_extension("mp4");
        fs::write(&published, b"")?;
        drop(capture);

        let mut capture = Capture::new(root.path().into(), root.path().into())?;
        assert!(capture.jobs[0].ready());
        assert!(capture.latest_copy.is_none());
        capture.stop()?;
        assert!(matches!(
            capture.poll().as_slice(),
            [CaptureEvent::Error(_)]
        ));
        assert!(capture.jobs[0].failed);
        assert_eq!(fs::read(published)?, b"");
        assert_eq!(fs::read(dir.join(Segments::Transport.part(0)))?, b"segment");
        assert_eq!(Job::load(dir)?.intent.end, Some(1.));
        Ok(())
    }

    #[test]
    fn failed_export_keeps_pinned_data_for_recovery() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut capture = Capture::new(root.path().into(), root.path().into())?;
        let dir = queue_export(&mut capture)?;
        // Make playlist creation fail before launching a media process.
        fs::create_dir(dir.join("inputs.m3u8"))?;
        capture.stop()?;
        assert!(matches!(capture.poll().as_slice(),
            [CaptureEvent::Error(message)] if message.starts_with("Saving recording:")
        ));
        assert!(capture.jobs[0].failed);
        assert!(capture.check_update_exports(false).is_err());
        assert!(capture.check_update_exports(true).is_err());
        assert_eq!(Job::load(dir.clone())?.intent.end, Some(1.));
        assert_eq!(fs::read(dir.join(Segments::Transport.part(0)))?, b"segment");
        Ok(())
    }

    #[test]
    fn cleanup_error_follows_completion_and_leftovers_block_updates() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut capture = Capture::new(root.path().into(), root.path().into())?;
        let dir = queue_export(&mut capture)?;
        capture.exporter = Some((
            dir,
            thread::spawn(|| {
                Ok((
                    "saved.mp4".into(),
                    "clip".into(),
                    Err(std::io::Error::other("busy")),
                ))
            }),
        ));
        capture.check_update_exports(false)?;
        capture.stop()?;
        assert!(matches!(capture.poll().as_slice(),
            [CaptureEvent::Completed { copy: None, .. }, CaptureEvent::Error(message)]
            if message == "Cleaning completed export: busy"
        ));
        assert!(capture.jobs.is_empty());
        assert!(capture.check_update_exports(true).is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn active_capture_keeps_its_monitor_when_display_index_changes() {
        let target = "display:4294967295";
        assert!(Capture::source(None, target, None).is_err());
        assert_eq!(
            Capture::source(Some(Selector::Display(42)), target, None).unwrap(),
            Selector::Display(42)
        );
    }
}
