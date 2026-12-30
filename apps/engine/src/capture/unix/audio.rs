//! Forward each pinned source over its own inherited socket. Both backends
//! supply 48 kHz stereo. The source format and device reader are platform-specific.
#[cfg(target_os = "macos")]
use crate::capture::tracks::{self, Track as Source};
use anyhow::{Context, Result, ensure};
#[cfg(target_os = "macos")]
use clipp_protocol::Settings;
use std::{
    os::{
        fd::AsRawFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

pub(in crate::capture) struct Track {
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<Result<()>>>,
}

impl Track {
    pub(in crate::capture) fn pipe(cmd: &mut Command, format: &str) -> Result<UnixStream> {
        let (reader, writer) = UnixStream::pair()?;
        writer.set_write_timeout(Some(Duration::from_secs(2)))?;
        let fd = reader.as_raw_fd();
        ensure!(fd > 2, "Audio pipe would replace a standard stream");
        #[cfg(target_os = "linux")]
        cmd.args(["-thread_queue_size", "64"]);
        cmd.args([
            "-probesize",
            "32",
            "-f",
            format,
            "-ar",
            "48000",
            "-ac",
            "2",
            "-i",
            &format!("pipe:{fd}"),
        ]);
        // SAFETY: the command owns the descriptor. Only the child clears
        // close-on-exec, using the async-signal-safe fcntl syscall.
        unsafe {
            cmd.pre_exec(move || {
                rustix::io::fcntl_setfd(&reader, rustix::io::FdFlags::empty()).map_err(Into::into)
            });
        }
        Ok(writer)
    }

    pub(in crate::capture) fn spawn(
        name: &'static str,
        record: impl FnOnce(&AtomicBool) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let worker = thread::Builder::new()
            .name(format!("audio-{name}"))
            .spawn(move || {
                record(&stopping).with_context(|| format!("Audio {name} input stopped"))
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }

    pub(in crate::capture) fn error(&mut self) -> Option<anyhow::Error> {
        if !self.worker.as_ref()?.is_finished() {
            return None;
        }
        match self.worker.take()?.join() {
            Ok(Err(error)) => Some(error),
            _ => Some(anyhow::anyhow!("Audio input worker stopped")),
        }
    }

    pub(super) fn finish(&mut self) -> Result<()> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("Audio input worker stopped"))??;
        }
        Ok(())
    }
}

impl Drop for Track {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[cfg(target_os = "macos")]
pub(in crate::capture) fn configure<T>(
    cmd: &mut Command,
    settings: &Settings,
    output: Option<&T>,
    mic: Option<&T>,
    mut attach: impl FnMut(&mut Command, &'static str, &T, usize) -> Result<Track>,
) -> Result<Vec<Track>> {
    let mut tracks = Vec::new();
    if output.is_none() && mic.is_none() {
        cmd.args(["-map", "0:v:0", "-an"]);
        return Ok(tracks);
    }
    let encoding = settings.encoding.unwrap_or_default();
    let options = settings.recording_options.unwrap_or_default();
    let layout = tracks::layout(settings);
    let mut system: Vec<_> = layout
        .iter()
        .copied()
        .filter(|s| matches!(s, Source::Game | Source::Application(_)))
        .collect();
    if system.is_empty() {
        system.push(Source::System);
    }
    // Application taps share a clock and worker. Each has a separate FFmpeg
    // input. The microphone is filtered once before splitting for the mix.
    let mut inputs = Vec::new();
    if let Some(device) = output {
        tracks.push(attach(cmd, "system", device, system.len())?);
        inputs.extend(system);
    }
    if let Some(device) = mic {
        tracks.push(attach(cmd, "mic", device, 1)?);
        inputs.push(Source::Microphone);
    }
    let mut chains = Vec::new();
    let mut mix = String::new();
    for (i, source) in inputs.iter().enumerate() {
        let n = i + 1;
        let mut chain = format!("[{n}:a]aresample=48000:async=1000:first_pts=0");
        let gain = if *source == Source::Microphone {
            if options.mono_mic {
                chain.push_str(",pan=mono|c0=0.5*c0+0.5*c1")
            }
            if encoding.suppress_mic_noise {
                chain.push_str(",afftdn=nf=-25")
            }
            options.mic_volume
        } else {
            options.system_volume
        };
        chain.push_str(&format!(
            ",aformat=channel_layouts=stereo,volume={gain}/100"
        ));
        if let Some(slot) = layout.iter().position(|track| track == source) {
            chain.push_str(&format!(",asplit=2[track{slot}]"))
        }
        chain.push_str(&format!("[mix{n}]"));
        chains.push(chain);
        mix.push_str(&format!("[mix{n}]"));
    }
    if layout.contains(&Source::System) && inputs.len() == 1 {
        // Separate mode keeps the disabled track as long as the input.
        let off = if output.is_some() { 2 } else { 1 };
        chains.push(format!(
            "{mix}asplit=2[mix][mute];[mute]volume=0[track{off}]"
        ));
    } else {
        chains.push(format!(
            "{mix}amix=inputs={}:normalize=0[mix]",
            inputs.len()
        ));
    }
    cmd.args([
        "-filter_complex",
        &chains.join(";"),
        "-map",
        "0:v:0",
        "-map",
        "[mix]",
    ]);
    for slot in 1..layout.len() {
        cmd.args(["-map", &format!("[track{slot}]")]);
    }
    cmd.args([
        "-c:a",
        "aac",
        "-b:a",
        &format!("{}k", encoding.audio.kbps()),
        "-ar",
        "48000",
        "-ac",
        "2",
    ]);
    Ok(tracks)
}
