use clipp_protocol::mixer::{RecordedMix, Source};
use clipp_protocol::{APPLICATION_AUDIO, AudioTracks, Settings};

/// Output order is fixed by the effective settings, never by discovery order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Track {
    Mix,
    System,
    Game,
    Microphone,
    Application(usize),
}

pub(super) fn layout(settings: &Settings) -> Vec<Track> {
    if settings.desktop_audio.is_empty() && settings.microphone.is_empty() {
        return vec![];
    }
    let mut tracks = vec![Track::Mix];
    if let Some(p) = &settings.preferences {
        match p.audio_tracks {
            AudioTracks::Mixed => {}
            AudioTracks::PerApplication if settings.desktop_audio == APPLICATION_AUDIO => {
                if p.game_volume.is_some() {
                    tracks.push(Track::Game);
                }
                if !settings.microphone.is_empty() {
                    tracks.push(Track::Microphone);
                }
                tracks.extend((0..p.applications.len()).map(Track::Application));
            }
            // A game preset can override application capture with a device.
            _ => tracks.extend([Track::System, Track::Microphone]),
        }
    }
    tracks
}

#[derive(Clone, Default)]
pub(super) struct Audio {
    pub names: Vec<String>,
    pub mix: Option<RecordedMix>,
}

pub(super) fn recorded(settings: &Settings) -> Option<RecordedMix> {
    let tracks = layout(settings);
    if tracks.len() < 2 {
        return None;
    }
    let options = settings.recording_options.unwrap_or_default();
    let prefs = settings.preferences.as_ref()?;
    let mut system = None;
    let sources = tracks[1..]
        .iter()
        .map(|track| {
            let grouped = matches!(track, Track::Game | Track::Application(_));
            if grouped {
                system = Some(options.system_volume);
            }
            let level = match *track {
                Track::System if settings.desktop_audio.is_empty() => 0,
                Track::System => options.system_volume,
                Track::Microphone if settings.microphone.is_empty() => 0,
                Track::Microphone => options.mic_volume,
                Track::Game => prefs.game_volume.unwrap_or(0),
                Track::Application(i) => prefs.applications[i].volume,
                Track::Mix => unreachable!(),
            };
            let pre_fader = cfg!(any(windows, target_os = "linux"));
            Source {
                level,
                grouped,
                pre_fader,
            }
        })
        .collect();
    Some(RecordedMix { system, sources })
}

/// Feed unity gain only for independently editable sources. Keep hard
/// zeroes, exclusion, PTT and all gains inside an aggregate track intact.
pub(super) fn isolated_inputs(settings: &Settings) -> (Settings, Vec<f32>) {
    let mut inputs = settings.clone();
    let Some(mix) = recorded(settings) else {
        return (inputs, vec![]);
    };
    let unity = |gain| if gain == 0 { 0 } else { 100 };
    let options = inputs.recording_options.get_or_insert_default();
    options.system_volume = unity(options.system_volume);
    options.mic_volume = unity(options.mic_volume);
    if mix.system.is_some() {
        let prefs = inputs.preferences.as_mut().unwrap();
        prefs.game_volume = prefs.game_volume.map(unity);
        for app in &mut prefs.applications {
            app.volume = unity(app.volume);
        }
    }
    let gains = mix
        .sources
        .iter()
        .map(|s| {
            let bus = if s.grouped { mix.system.unwrap() } else { 100 };
            f32::from(bus) * f32::from(s.level) / 10000.
        })
        .collect();
    (inputs, gains)
}

pub(super) fn audio(settings: &Settings) -> Audio {
    let mut names = Vec::<String>::new();
    for track in layout(settings) {
        let name = match track {
            Track::Mix => "Recording mix".into(),
            Track::System => "System and applications".into(),
            Track::Game => "Game".into(),
            Track::Microphone => "Microphone".into(),
            Track::Application(index) => {
                let app = &settings.preferences.as_ref().unwrap().applications[index];
                let stem = app
                    .executable
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                let base: String = stem.trim().chars().take(42).collect();
                let base = if valid_name(&base) {
                    base
                } else {
                    format!("Application {}", index + 1)
                };
                let mut name = base.clone();
                let mut n = 2;
                while names
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&name))
                {
                    name = format!("{base} ({n})");
                    n += 1;
                }
                name
            }
        };
        names.push(name);
    }
    Audio {
        names,
        mix: recorded(settings),
    }
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.chars().count() <= 48
        && !name.contains(['/', '\\', ':'])
        && !name.contains(char::is_control)
}

#[test]
fn isolated_capture_preserves_privacy_and_aggregate_levels() {
    use clipp_protocol::{ApplicationAudio, Preferences, RecordingOptions};
    let mut settings = Settings {
        desktop_audio: APPLICATION_AUDIO.into(),
        microphone: "mic".into(),
        recording_options: Some(RecordingOptions {
            system_volume: 50,
            mic_volume: 0,
            ..Default::default()
        }),
        preferences: Some(Preferences {
            audio_tracks: AudioTracks::PerApplication,
            game_volume: Some(0),
            talk_key: 0xA3,
            applications: vec![ApplicationAudio {
                executable: "Chat.exe".into(),
                volume: 70,
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    let (inputs, gains) = isolated_inputs(&settings);
    assert_eq!(gains, [0., 0., 0.35]);
    let prefs = inputs.preferences.unwrap();
    assert_eq!(prefs.talk_key, 0xA3);
    assert_eq!(prefs.game_volume, Some(0));
    assert_eq!(prefs.applications[0].volume, 100);
    assert_eq!(inputs.recording_options.unwrap().mic_volume, 0);
    settings.recording_options.as_mut().unwrap().system_volume = 0;
    let (inputs, gains) = isolated_inputs(&settings);
    assert_eq!(inputs.recording_options.unwrap().system_volume, 0);
    assert_eq!(gains, [0.; 3]);
    settings.preferences.as_mut().unwrap().audio_tracks = AudioTracks::Separate;
    settings.recording_options.as_mut().unwrap().system_volume = 50;
    settings.microphone.clear();
    let (inputs, gains) = isolated_inputs(&settings);
    assert_eq!(gains, [0.5, 0.]);
    assert_eq!(inputs.preferences.unwrap().applications[0].volume, 70);
    settings.preferences.as_mut().unwrap().audio_tracks = AudioTracks::Mixed;
    assert!(recorded(&settings).is_none());
    assert_eq!(
        isolated_inputs(&settings)
            .0
            .recording_options
            .unwrap()
            .system_volume,
        50
    );
}
