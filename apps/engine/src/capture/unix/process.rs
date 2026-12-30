use super::{EncoderFailure, audio, encoding::EncoderCommand};
use crate::capture::platform::{self, Input, Prepared};
use crate::capture::progress::Progress;
use anyhow::{Context, Result, bail, ensure};
use clipp_protocol::Settings;
use std::{
    io,
    path::Path,
    process::{Child, ChildStdin, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

fn pipe_closed(error: &anyhow::Error) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|err| {
        matches!(
            err.kind(),
            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
        )
    })
}

fn input_failure(
    errors: impl Iterator<Item = anyhow::Error>,
    progress: &Mutex<Progress>,
) -> Option<String> {
    // Losing one source can make FFmpeg close every other input. Report
    // the original failure even if we observed a broken pipe first.
    let error = errors.min_by_key(|e| (pipe_closed(e), e.is::<EncoderFailure>()))?;
    let mut reason = if error.is::<EncoderFailure>() {
        format!("{error:#}")
    } else if pipe_closed(&error) {
        // An encoder can close the pipes during initialization. Allow a retry.
        format!("FFmpeg closed an input pipe. {error:#}")
    } else {
        format!("Capture input: {error:#}")
    };
    // Keep the worker's failure alongside FFmpeg's diagnostics. A stalled
    // demuxer can exhaust an audio queue while the encoder is still running.
    let details = progress.lock().unwrap().message();
    if !details.is_empty() {
        reason.push_str("\nFFmpeg: ");
        reason.push_str(&details);
    }
    Some(reason)
}

pub(in crate::capture) struct Encoder {
    pub child: Child,
    pub progress: Arc<Mutex<Progress>>,
    pub name: String,
    pub(in crate::capture) input: Arc<Input>,
    audio: Vec<audio::Track>,
    #[cfg(target_os = "linux")]
    game: platform::Game,
    writer: Option<thread::JoinHandle<Result<()>>>,
    stop: mpsc::Sender<()>,
}

// Opening audio devices and hardware codecs can block the pipe at startup.
// Sample the latest frame on each deadline. FFmpeg uses actual arrival
// timestamps and fills skipped intervals at the requested output rate.
fn feed(
    input: Arc<Input>,
    mut pipe: ChildStdin,
    fps: u32,
    compressed: bool,
    stop: Receiver<()>,
) -> Result<()> {
    #[cfg(target_os = "macos")]
    let origin = input.start_clock(compressed);
    #[cfg(not(target_os = "macos"))]
    let origin = Instant::now();
    let mut index = 0u64;
    loop {
        let due = Duration::from_secs_f64(index as f64 / f64::from(fps));
        if !matches!(
            stop.recv_timeout(due.saturating_sub(origin.elapsed())),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            break;
        }
        input.write_frame(&mut pipe, index == 0)?;
        let elapsed = (origin.elapsed().as_secs_f64() * f64::from(fps)) as u64;
        index += 1;
        if compressed {
            // Compressed streams carry exactly one access unit per output
            // interval. The muxer cannot duplicate frames for us.
            if elapsed > index + u64::from(fps) {
                return Err(anyhow::anyhow!(
                    "The hardware encoder cannot keep up. Reduce resolution or frame rate"
                )
                .context(EncoderFailure));
            }
        } else {
            index = index.max(elapsed);
        }
    }
    Ok(())
}

impl Encoder {
    #[cfg(target_os = "linux")]
    pub(in crate::capture) fn needs_game_lookup(_settings: &Settings) -> bool {
        true
    }

    #[cfg(target_os = "linux")]
    pub fn set_audio_game(&self, exe: Option<std::path::PathBuf>) {
        *self.game.lock().unwrap() = exe;
    }

    pub fn spawn(
        dir: &Path,
        settings: &Settings,
        prepared: &Prepared,
        name: &str,
        initial_game: Option<&Path>,
    ) -> Result<Self> {
        let path = clipp_protocol::media::media_dir()?.join("ffmpeg");
        let input = &prepared.video;
        #[cfg(target_os = "linux")]
        let game = prepared.audio.game.clone();
        let EncoderCommand {
            mut cmd,
            audio,
            compressed,
        } = platform::command(
            &path,
            prepared,
            settings,
            name,
            initial_game.map(Path::to_owned),
        )?;
        let mut child = cmd
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            // Progress goes to stderr. Keep the run lease on FFmpeg's unused
            // stdout so it survives an engine crash until the last HLS rename.
            .stdout(crate::capture::spool::writer_lease(dir)?)
            .spawn()
            .context("Start FFmpeg encoder")?;
        drop(cmd);
        let fps = settings.fps;
        let progress = Progress::watch(child.stderr.take().unwrap(), fps);
        let (stop, rx) = mpsc::channel();
        let pipe = child.stdin.take().unwrap();
        let mut encoder = Self {
            child,
            progress,
            name: name.into(),
            input: input.clone(),
            audio,
            #[cfg(target_os = "linux")]
            game,
            writer: None,
            stop,
        };
        let stream = input.clone();
        encoder.writer = Some(
            thread::Builder::new()
                .name("video-input".into())
                .spawn(move || feed(stream, pipe, fps, compressed, rx))?,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(error) = encoder.input_error() {
                bail!("{error}")
            }
            if encoder.child.try_wait()?.is_some() {
                bail!("FFmpeg exited. {}", encoder.message())
            }
            if encoder.progress.lock().unwrap().frames > 0 {
                return Ok(encoder);
            }
            thread::sleep(Duration::from_millis(20));
        }
        bail!("Encoder produced no video frames. {}", encoder.message())
    }

    pub fn input_error(&mut self) -> Option<String> {
        let video = if self.writer.as_ref().is_some_and(|w| w.is_finished()) {
            match self.writer.take()?.join() {
                Ok(result) => result.err(),
                Err(_) => Some(anyhow::anyhow!("Video input worker stopped")),
            }
        } else {
            None
        };
        let audio = self.audio.iter_mut().filter_map(audio::Track::error);
        input_failure(audio.chain(video), &self.progress)
    }

    pub fn finish(&mut self) -> Result<()> {
        #[cfg(target_os = "macos")]
        let drain = self.input.begin_audio_drain();
        #[cfg(target_os = "linux")]
        let drain = false;
        let _ = self.stop.send(());
        // A successful muxer exit alone does not guarantee delivery of the
        // final samples. Let buffered tracks flush before EOF.
        let drained = if drain {
            self.audio.iter_mut().try_for_each(audio::Track::finish)
        } else {
            Ok(())
        };
        self.audio.clear();
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            if let Some(status) = self.child.try_wait()? {
                if let Err(error) = drained {
                    bail!("Audio drain failed: {error:#}. {}", self.message());
                }
                ensure!(status.success(), "FFmpeg stopped. {}", self.message());
                return Ok(());
            }
            if Instant::now() >= deadline {
                self.child.kill()?;
                self.child.wait()?;
                bail!("Encoder did not finish. Completed segments were retained")
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoder_pipe_closure_and_device_loss_have_different_retry_rules() {
        let closed = || {
            anyhow::Error::from(io::Error::from(io::ErrorKind::BrokenPipe))
                .context("PulseAudio system input stopped")
        };
        let progress = Mutex::new(Progress::default());
        let message = input_failure([closed()].into_iter(), &progress).unwrap();
        assert!(message.contains("PulseAudio system input stopped"));
        assert!(!super::super::source_failure(&message));

        let lost = anyhow::anyhow!("Microphone disconnected");
        let message = input_failure([closed(), lost].into_iter(), &progress).unwrap();
        assert!(message.contains("Microphone disconnected"));
        assert!(super::super::source_failure(&message));
    }

    #[test]
    fn first_frame_rejection_retries_but_never_masks_source_loss() {
        let failed = || anyhow::anyhow!("Rejected the first surface").context(EncoderFailure);
        let progress = Mutex::new(Progress::default());
        let message = input_failure([failed()].into_iter(), &progress).unwrap();
        assert!(message.contains("Rejected the first surface"));
        assert!(!super::super::source_failure(&message));

        let lost = anyhow::anyhow!("Screen sharing stopped");
        let message = input_failure([failed(), lost].into_iter(), &progress).unwrap();
        assert!(message.contains("Screen sharing stopped"));
        assert!(super::super::source_failure(&message));
    }
}
