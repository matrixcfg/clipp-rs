//! Pin recording devices and output monitors through libpulse, then mix
//! their PCM streams in FFmpeg without changing desktop routing.
use anyhow::{Result, ensure};
use clipp_protocol::{APPLICATION_AUDIO, Choice, Settings};
use std::{
    path::PathBuf,
    process::Command,
    sync::{Arc, Mutex},
};

mod applications;
mod client;
mod devices;
mod stream;
use crate::capture::unix::audio::Track;
pub(super) use devices::Inputs;

pub(in crate::capture) type Game = Arc<Mutex<Option<PathBuf>>>;

pub(super) fn choices() -> (Vec<Choice>, Vec<Choice>, Vec<Choice>) {
    let (mut output, mics) = devices::choices();
    let apps = applications::choices()
        .inspect(|_| {
            output.push(Choice {
                id: APPLICATION_AUDIO.into(),
                label: "Specific applications".into(),
            });
        })
        .unwrap_or_default();
    (output, mics, apps)
}

pub(super) fn prepare(settings: &Settings) -> Result<Inputs> {
    ensure!(
        settings
            .preferences
            .as_ref()
            .is_none_or(|p| p.talk_key == 0),
        "Push to talk requires a supported input binding"
    );
    let output = if settings.desktop_audio == APPLICATION_AUDIO {
        ""
    } else {
        &settings.desktop_audio
    };
    Inputs::open(output, &settings.microphone)
}

pub(super) fn configure(
    cmd: &mut Command,
    settings: &Settings,
    devices: &Inputs,
) -> Result<Vec<Track>> {
    let mut tracks = Vec::new();
    let output = devices.output.as_ref();
    let mic = devices.microphone.as_ref();
    let apps = settings.desktop_audio == APPLICATION_AUDIO;
    if !apps && output.is_none() && mic.is_none() {
        cmd.args(["-map", "0:v:0", "-an"]);
        return Ok(tracks);
    }
    let encoding = settings.encoding.unwrap_or_default();
    let options = settings.recording_options.unwrap_or_default();
    let layout = crate::capture::tracks::layout(settings);
    let separate = layout.len() > 1;
    let mut chains = Vec::new();
    let mut mix = String::new();
    let mut inputs = 0;
    use crate::capture::tracks::Track as Output;
    if apps {
        let (taps, gains) = crate::capture::tracks::isolated_inputs(settings);
        let mut app_gains = layout
            .iter()
            .skip(1)
            .zip(gains)
            .filter_map(|(track, gain)| (*track != Output::Microphone).then_some(gain));
        let (worker, slots) = applications::attach(cmd, &taps, devices.game.clone())?;
        tracks.push(worker);
        for label in slots {
            inputs += 1;
            let mut chain = format!("[{inputs}:a]aformat=channel_layouts=stereo");
            if separate && !label.is_empty() {
                let gain = app_gains.next().expect("application track layout");
                chain.push_str(&format!(
                    ",asplit=2[{label}][raw{inputs}];[raw{inputs}]volume={gain}"
                ));
            }
            chain.push_str(&format!("[appmix{inputs}]"));
            chains.push(chain);
            mix.push_str(&format!("[appmix{inputs}]"));
        }
    }
    for (name, device, gain) in [
        ("system", output, options.system_volume),
        ("mic", mic, options.mic_volume),
    ] {
        let Some(source) = device else { continue };
        tracks.push(Track::attach(cmd, name, source)?);
        inputs += 1;
        let mut chain = format!("[{inputs}:a]aresample=48000:async=1000:first_pts=0");
        if name == "mic" {
            if options.mono_mic {
                chain.push_str(",pan=mono|c0=0.5*c0+0.5*c1")
            }
            if encoding.suppress_mic_noise {
                chain.push_str(",afftdn=nf=-25")
            }
        }
        chain.push_str(",aformat=channel_layouts=stereo");
        // Zero is a privacy gate, so silence both branches before splitting.
        if gain == 0 {
            chain.push_str(",volume=0");
        }
        if separate {
            chain.push_str(&format!(",asplit=2[{name}][{name}raw];[{name}raw]"));
        } else {
            chain.push(',');
        }
        chain.push_str(&format!("volume={gain}/100[{name}mix]"));
        chains.push(chain);
        mix.push_str(&format!("[{name}mix]"));
    }
    if layout.contains(&Output::System) && inputs == 1 {
        // Keep the disabled track silent and exactly as long as the input.
        // All pipes now end on stop, so FFmpeg can drain without -shortest
        // buffering live audio while it waits for the next video frame.
        let off = if output.is_some() || apps {
            "mic"
        } else {
            "system"
        };
        chains.push(format!("{mix}asplit=2[mix][mute];[mute]volume=0[{off}]"));
    } else {
        chains.push(format!("{mix}amix=inputs={inputs}:normalize=0[mix]"));
    }
    cmd.args([
        "-filter_complex",
        &chains.join(";"),
        "-map",
        "0:v:0",
        "-map",
        "[mix]",
    ]);
    for track in layout.iter().skip(1) {
        let label = match track {
            Output::Microphone => "mic".into(),
            Output::System => "system".into(),
            Output::Game => "game".into(),
            Output::Application(i) => format!("app{i}"),
            Output::Mix => unreachable!(),
        };
        cmd.args(["-map", &format!("[{label}]")]);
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn application_audio_never_falls_back_to_the_default_monitor() {
        let settings = Settings {
            desktop_audio: clipp_protocol::APPLICATION_AUDIO.into(),
            ..Default::default()
        };
        let inputs = prepare(&settings).unwrap();
        assert!(inputs.output.is_none() && inputs.microphone.is_none());
    }
}
