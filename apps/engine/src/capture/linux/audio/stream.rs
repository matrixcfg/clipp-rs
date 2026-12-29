//! Own one device stream for the lifetime of an encoder. The FFmpeg PulseAudio
//! demuxer permits a server to rescue its stream onto a different input.
use super::{client::Client, devices::Source};
use anyhow::{Context, Result, ensure};
use libpulse_binding::{
    def::BufferAttr,
    proplist::Proplist,
    sample::{Format, Spec},
    stream::{self, PeekResult, Stream},
};
use std::{
    io::{self, Read, Write},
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

pub(in crate::capture::linux) struct Track {
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<Result<()>>>,
}

impl Track {
    pub(super) fn attach(cmd: &mut Command, name: &'static str, source: &Source) -> Result<Self> {
        let writer = Self::pipe(cmd, "s16le")?;
        let source = source.to_owned();
        Self::spawn(name, move |stop| record(name, &source, writer, stop))
    }

    pub(super) fn pipe(cmd: &mut Command, format: &str) -> Result<UnixStream> {
        let (reader, writer) = UnixStream::pair()?;
        writer.set_write_timeout(Some(Duration::from_secs(2)))?;
        let fd = reader.as_raw_fd();
        ensure!(fd > 2, "Audio pipe would replace a standard stream");
        cmd.args([
            "-thread_queue_size",
            "64",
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

    pub(super) fn spawn(
        name: &'static str,
        record: impl FnOnce(&AtomicBool) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let worker = thread::Builder::new()
            .name(format!("audio-{name}"))
            .spawn(move || {
                record(&stopping).with_context(|| format!("PulseAudio {name} input stopped"))
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }

    pub(in crate::capture::linux) fn error(&mut self) -> Option<anyhow::Error> {
        if !self.worker.as_ref()?.is_finished() {
            return None;
        }
        match self.worker.take()?.join() {
            Ok(Err(error)) => Some(error),
            _ => Some(anyhow::anyhow!("PulseAudio input worker stopped")),
        }
    }
}

impl Drop for Track {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(super) fn open(
    client: &mut Client,
    name: &str,
    device: &str,
    playback: Option<u32>,
) -> Result<Stream> {
    let spec = Spec {
        format: Format::S16le,
        channels: 2,
        rate: 48_000,
    };
    let attr = BufferAttr {
        maxlength: u32::MAX,
        fragsize: 960 * 4, // 20 ms of stereo PCM
        ..Default::default()
    };
    let mut properties = Proplist::new().context("Create audio properties")?;
    for key in [
        "node.dont-reconnect",
        "node.dont-fallback",
        "node.dont-move",
    ] {
        properties
            .set_str(key, "true")
            .ok()
            .context("Set PipeWire routing policy")?;
    }
    let mut input =
        Stream::new_with_proplist(&mut client.context, name, &spec, None, &mut properties)
            .context("Create audio stream")?;
    if let Some(index) = playback {
        input.set_monitor_stream(index)?;
    }
    input.connect_record(
        Some(device),
        Some(&attr),
        stream::FlagSet::DONT_MOVE | stream::FlagSet::ADJUST_LATENCY,
    )?;
    Ok(input)
}

fn record(name: &str, device: &Source, mut pipe: UnixStream, stop: &AtomicBool) -> Result<()> {
    let mut client = Client::connect()?;
    let mut input = open(&mut client, name, &device.name, None)?;
    while !stop.load(Ordering::Relaxed) {
        client.poll()?;
        ensure!(
            input.get_state().is_good(),
            "Selected audio device disconnected"
        );
        if input.get_state() != stream::State::Ready {
            continue;
        }
        ensure!(
            input.get_device_index() == Some(device.index)
                && input.get_device_name().as_deref() == Some(device.name.as_str()),
            "Audio source changed. Restart capture"
        );
        while input.readable_size().unwrap_or(0) > 0 {
            match input.peek()? {
                PeekResult::Empty => break,
                PeekResult::Data(bytes) => pipe.write_all(bytes)?,
                PeekResult::Hole(size) => {
                    io::copy(&mut io::repeat(0).take(size as u64), &mut pipe)?;
                }
            }
            input.discard()?;
        }
    }
    Ok(())
}
