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
    os::unix::net::UnixStream,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::capture::unix::audio::Track;
impl Track {
    pub(super) fn attach(
        cmd: &mut std::process::Command,
        name: &'static str,
        source: &Source,
    ) -> Result<Self> {
        let writer = Self::pipe(cmd, "s16le")?;
        let source = source.to_owned();
        Self::spawn(name, move |stop| record(name, &source, writer, stop))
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
