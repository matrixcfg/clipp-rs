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
            AudioTracks::PerApplication
                if cfg!(target_os = "macos") && settings.desktop_audio == APPLICATION_AUDIO =>
            {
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

pub(super) fn names(settings: &Settings) -> Vec<String> {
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
    names
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.chars().count() <= 48
        && !name.contains(['/', '\\', ':'])
        && !name.contains(char::is_control)
}
