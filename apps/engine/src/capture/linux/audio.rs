//! Pin recording devices and output monitors through libpulse, then mix
//! their PCM streams in FFmpeg without changing desktop routing.
use anyhow::{Result, ensure};
use clipp_protocol::Settings;
use std::process::Command;

mod client;
mod devices;
mod stream;
use crate::capture::unix::audio::Track;
pub(super) use devices::{Inputs, choices};

impl super::Input {
    pub(in crate::capture) fn begin_audio_drain(&self) -> bool {
        // PulseAudio writes directly to the socket. Dropping each track
        // cancels its reader without a separate queue to drain.
        false
    }
}

pub(super) fn prepare(settings: &Settings) -> Result<Inputs> {
    ensure!(
        settings.desktop_audio != clipp_protocol::APPLICATION_AUDIO,
        "Application-only audio is unavailable. Select an output or turn off system audio"
    );
    ensure!(
        settings
            .preferences
            .as_ref()
            .is_none_or(|p| p.talk_key == 0),
        "Push to talk requires a supported input binding"
    );
    Inputs::open(&settings.desktop_audio, &settings.microphone)
}

pub(super) fn configure(
    cmd: &mut Command,
    settings: &Settings,
    devices: &Inputs,
) -> Result<Vec<Track>> {
    crate::capture::unix::audio::configure(
        cmd,
        settings,
        devices.output.as_ref(),
        devices.microphone.as_ref(),
        |cmd, name, source, _| {
            let source = source.clone();
            cmd.args(["-thread_queue_size", "64"]);
            let pipe = Track::pipe(cmd, "s16le")?;
            Track::spawn(name, move |stop| stream::record(name, &source, pipe, stop))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn application_audio_never_falls_back_to_the_default_monitor() {
        let settings = Settings {
            desktop_audio: clipp_protocol::APPLICATION_AUDIO.into(),
            ..Default::default()
        };
        assert!(prepare(&settings).is_err());
    }
}
