//! Forward each pinned source over its own inherited socket. Both backends
//! supply 48 kHz stereo. The source format and device reader are platform-specific.
use anyhow::{Context, Result, ensure};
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
    pub(in crate::capture) fn attach(
        cmd: &mut Command,
        name: &'static str,
        format: &str,
        record: impl FnOnce(UnixStream, &AtomicBool) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let (reader, writer) = UnixStream::pair()?;
        writer.set_write_timeout(Some(Duration::from_secs(2)))?;
        let fd = reader.as_raw_fd();
        ensure!(fd > 2, "Audio pipe would replace a standard stream");
        // The bundled macOS FFmpeg treats thread_queue_size as a muxer
        // option. Its input backlog is already bounded by the PCM writer.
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
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let worker = thread::Builder::new()
            .name(format!("audio-{name}"))
            .spawn(move || {
                record(writer, &stopping).with_context(|| format!("Audio {name} input stopped"))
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

pub(in crate::capture) fn configure<T>(
    cmd: &mut Command,
    settings: &Settings,
    output: Option<&T>,
    mic: Option<&T>,
    mut attach: impl FnMut(&mut Command, &'static str, &T) -> Result<Track>,
) -> Result<Vec<Track>> {
    let mut tracks = Vec::new();
    if output.is_none() && mic.is_none() {
        cmd.args(["-map", "0:v:0", "-an"]);
        return Ok(tracks);
    }
    let encoding = settings.encoding.unwrap_or_default();
    let options = settings.recording_options.unwrap_or_default();
    let separate = settings
        .preferences
        .as_ref()
        .is_some_and(|p| p.separate_tracks);
    let mut chains = Vec::new();
    let mut mix = String::new();
    for (name, device, gain) in [
        ("system", output, options.system_volume),
        ("mic", mic, options.mic_volume),
    ] {
        let Some(source) = device else { continue };
        tracks.push(attach(cmd, name, source)?);
        let inputs = tracks.len();
        let mut chain = format!("[{inputs}:a]aresample=48000:async=1000:first_pts=0");
        if name == "mic" {
            if options.mono_mic {
                chain.push_str(",pan=mono|c0=0.5*c0+0.5*c1")
            }
            if encoding.suppress_mic_noise {
                chain.push_str(",afftdn=nf=-25")
            }
        }
        chain.push_str(&format!(
            ",aformat=channel_layouts=stereo,volume={gain}/100"
        ));
        if separate {
            chain.push_str(&format!(",asplit=2[{name}]"))
        }
        chain.push_str(&format!("[{name}mix]"));
        chains.push(chain);
        mix.push_str(&format!("[{name}mix]"));
    }
    if separate && tracks.len() == 1 {
        // Keep the disabled track silent and exactly as long as the input.
        // All pipes now end on stop, so FFmpeg can drain without -shortest
        // buffering live audio while it waits for the next video frame.
        let off = if output.is_some() { "mic" } else { "system" };
        chains.push(format!("{mix}asplit=2[mix][mute];[mute]volume=0[{off}]"));
    } else {
        chains.push(format!(
            "{mix}amix=inputs={}:normalize=0[mix]",
            tracks.len()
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
    if separate {
        cmd.args(["-map", "[system]", "-map", "[mic]"]);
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
