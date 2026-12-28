use super::{Selector, audio::Audio};
use crate::capture::progress::Progress;
use crate::media_process::{media_command, supervise};
use anyhow::{Context, Result, bail};
use clipp_protocol::Settings;
use memmap2::MmapMut;
use std::{
    fs::OpenOptions,
    io::Write,
    os::windows::io::OwnedHandle,
    path::Path,
    process::{Child, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

// The cutoff is independent of the PCM pipe, which can still contain audio when Stop is pressed.
pub(super) struct StopClock(MmapMut);

impl StopClock {
    pub fn open(dir: &Path, create: bool) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(create)
            .open(dir.join("stop-clock"))?;
        if create {
            (&file).write_all(&u64::MAX.to_ne_bytes())?;
        }
        anyhow::ensure!(file.metadata()?.len() == 8, "Invalid capture stop clock");
        // Windows keeps the mapped file's size fixed. Both processes use only aligned atomic access.
        Ok(Self(unsafe { MmapMut::map_mut(&file)? }))
    }

    fn value(&self) -> &AtomicU64 {
        unsafe { &*self.0.as_ptr().cast::<AtomicU64>() }
    }

    pub fn deadline(&self) -> u64 {
        self.value().load(Ordering::Acquire)
    }

    fn stop_at(&self, elapsed: Duration) {
        self.value()
            .store(elapsed.as_micros() as u64, Ordering::Release);
    }
}

pub(in crate::capture) struct Encoder {
    pub child: Child,
    _guard: OwnedHandle,
    audio: Option<Audio>,
    pub progress: Arc<Mutex<Progress>>,
    progress_interval: f64,
    origin: Instant,
    cutoff: StopClock,
    pub name: String,
}

fn startup_ready(
    progress: &Progress,
    input_error: Option<String>,
    exited: bool,
    timed_out: bool,
) -> Result<bool> {
    if let Some(error) = input_error {
        bail!("{error}");
    }
    if exited {
        bail!("{}", progress.message());
    }
    if timed_out {
        if progress.source_ready {
            bail!(
                "Encoder produced no video frames within five seconds. {}",
                progress.message()
            );
        }
        bail!(
            "No frames from selected capture target within five seconds. {}",
            progress.message()
        );
    }
    Ok(progress.encoder_ready)
}

impl Encoder {
    pub fn set_audio_game(&self, exe: Option<std::path::PathBuf>) {
        if let Some(audio) = &self.audio {
            *audio.game.lock().unwrap() = exe;
        }
    }
    pub fn spawn(
        dir: &Path,
        settings: &Settings,
        source: &Selector,
        name: &str,
        initial_game: Option<std::path::PathBuf>,
    ) -> Result<Self> {
        let cutoff = StopClock::open(dir, true)?;
        let origin = Instant::now();
        let wall_us = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros();
        let config = super::encoding::WorkerConfig::new(settings, *source, name, wall_us);
        let mut cmd = media_command(&std::env::current_exe()?);
        cmd.current_dir(dir)
            .arg("--capture-worker")
            .arg(serde_json::to_string(&config)?)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .stdout(Stdio::null());
        let mut child = cmd.spawn().context("Launching native capture worker")?;
        let guard = supervise(&mut child)?;
        let progress = Progress::watch(child.stderr.take().unwrap());
        let mut encoder = Self {
            child,
            _guard: guard,
            progress,
            progress_interval: (1.0 / f64::from(settings.fps)).max(0.35),
            origin,
            cutoff,
            audio: None,
            name: name.strip_suffix("-nv12").unwrap_or(name).into(),
        };
        if config.tracks > 0 {
            encoder.audio = Some(Audio::start(
                encoder.child.stdin.take().unwrap(),
                settings,
                config.tracks,
                origin,
                initial_game,
            )?);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let timed_out = Instant::now() >= deadline;
            let exited = !timed_out && encoder.child.try_wait()?.is_some();
            // The mixer records its failure before closing stdin, which can end the worker.
            if startup_ready(
                &encoder.progress.lock().unwrap(),
                encoder.input_error(),
                exited,
                timed_out,
            )? {
                return Ok(encoder);
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn position(&self) -> f64 {
        self.progress
            .lock()
            .unwrap()
            .position(self.progress_interval)
    }
    pub fn message(&self) -> String {
        self.progress.lock().unwrap().message()
    }
    pub fn input_error(&self) -> Option<String> {
        self.audio.as_ref()?.failure.lock().unwrap().take()
    }
    pub fn finish(&mut self) -> Result<()> {
        let end = Instant::now();
        self.cutoff.stop_at(end.duration_since(self.origin));
        if let Some(audio) = &self.audio {
            audio.signal(end);
        } else if let Some(mut stdin) = self.child.stdin.take() {
            let _ = stdin.write_all(b"q\n");
        }
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if let Some(exit) = self.child.try_wait()? {
                if exit.success() {
                    return Ok(());
                }
                bail!("Capture stopped with {exit}. {}", self.message());
            }
            thread::sleep(Duration::from_millis(20));
        }
        self.child.kill()?;
        self.child.wait()?;
        bail!("Capture target stopped delivering frames. Completed segments were retained")
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if let Some(audio) = &self.audio {
            audio.signal(Instant::now());
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod stop_tests;

#[cfg(test)]
mod tests {
    use super::super::source_failure;
    use super::*;

    #[test]
    fn mixer_failure_wins_over_worker_exit_readiness_and_timeout() {
        let mut progress = Progress::default();
        progress.record("source_ready=1".into());
        progress.record("Audio pipe closed".into());
        let loopback = "Application audio: Opening application loopback: synthetic failure";
        let endpoint = "Audio endpoint stopped: synthetic failure";
        for (failure, ready, exited, timed_out) in [
            (loopback, false, false, false),
            (loopback, false, true, false),
            (loopback, false, false, true),
            (loopback, true, false, false),
            (endpoint, true, false, false),
        ] {
            progress.encoder_ready = ready;
            let error = startup_ready(&progress, Some(failure.into()), exited, timed_out)
                .unwrap_err()
                .to_string();
            assert_eq!(error, failure);
            assert!(source_failure(&error));
        }
    }

    #[test]
    fn startup_preserves_video_fallback_without_mixer_errors() -> Result<()> {
        let mut progress = Progress::default();
        assert!(!startup_ready(&progress, None, false, false)?);
        let timeout = |progress: &Progress| {
            startup_ready(progress, None, false, true)
                .unwrap_err()
                .to_string()
        };
        assert!(source_failure(&timeout(&progress)));
        progress.record("source_ready=1".into());
        assert!(!source_failure(&timeout(&progress)));
        progress.record("encoder_ready=1".into());
        assert!(startup_ready(&progress, None, false, false)?);
        progress.record("Failed to open AMF encoder".into());
        let error = startup_ready(&progress, None, true, false).unwrap_err();
        assert_eq!(error.to_string(), "Failed to open AMF encoder");
        assert!(!source_failure(&error.to_string()));
        Ok(())
    }

    #[test]
    fn stopping_is_visible_to_the_worker_before_the_audio_pipe_closes() -> Result<()> {
        let run = tempfile::tempdir()?;
        let controller = StopClock::open(run.path(), true)?;
        let worker = StopClock::open(run.path(), false)?;
        assert_eq!(worker.deadline(), u64::MAX);
        controller.stop_at(Duration::from_micros(123_456));
        assert_eq!(worker.deadline(), 123_456);
        Ok(())
    }
}
