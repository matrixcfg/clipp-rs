//! Compare effective settings after applying the selected game's preset.
use clipp_protocol::{Preferences, Settings};

// On macOS, a failed input change must not leave the previous system mix
// or ungated microphone available to the next session shortcut. Keep other
// settings transactional until the replacement stream has actually opened.
pub(super) fn audio_changed(
    current: &Settings,
    next: &Settings,
    exe: Option<&std::path::Path>,
) -> bool {
    let defaults = Preferences::default();
    let a = current.preferences.as_ref().unwrap_or(&defaults);
    let b = next.preferences.as_ref().unwrap_or(&defaults);
    let levels = |s: &Settings| {
        let options = s.recording_options.unwrap_or_default();
        (options.system_volume, options.mic_volume)
    };
    let preset = |s: &Settings| {
        s.preset_for(exe)
            .map(|p| {
                (
                    p.desktop_audio.clone(),
                    p.microphone.clone(),
                    p.system_volume,
                    p.mic_volume,
                )
            })
            .unwrap_or_default()
    };
    current.desktop_audio != next.desktop_audio
        || current.microphone != next.microphone
        || a.talk_key != b.talk_key
        || a.applications != b.applications
        || a.game_volume != b.game_volume
        || levels(current) != levels(next)
        || (current.game_presets != next.game_presets && preset(current) != preset(next))
}

pub(super) fn keep_audio_selection(current: &mut Settings, next: &Settings) {
    current.desktop_audio.clone_from(&next.desktop_audio);
    current.microphone.clone_from(&next.microphone);
    current.game_presets.clone_from(&next.game_presets);
    let mut prefs = current.preferences.take().unwrap_or_default();
    let audio = next.preferences.as_ref().cloned().unwrap_or_default();
    prefs.applications = audio.applications;
    prefs.game_volume = audio.game_volume;
    prefs.talk_key = audio.talk_key;
    current.preferences = (prefs != Preferences::default()).then_some(prefs);
    let mut options = current.recording_options.unwrap_or_default();
    let levels = next.recording_options.unwrap_or_default();
    options.mic_volume = levels.mic_volume;
    options.system_volume = levels.system_volume;
    current.recording_options = (options != Default::default()).then_some(options);
}

pub(super) fn same_stream(current: &Settings, next: &Settings) -> bool {
    let defaults = Preferences::default();
    let audio = current.preferences.as_ref().unwrap_or(&defaults);
    let next_audio = next.preferences.as_ref().unwrap_or(&defaults);
    current.replay_enabled == next.replay_enabled
        && current.target == next.target
        && current.width == next.width
        && current.height == next.height
        && current.fps == next.fps
        && current.bitrate_kbps == next.bitrate_kbps
        && current.encoder == next.encoder
        && current.encoding.unwrap_or_default() == next.encoding.unwrap_or_default()
        && current.desktop_audio == next.desktop_audio
        && current.microphone == next.microphone
        && audio.applications == next_audio.applications
        && audio.game_volume == next_audio.game_volume
        && audio.talk_key == next_audio.talk_key
        && audio.separate_tracks == next_audio.separate_tracks
        && current
            .recording_options
            .unwrap_or_default()
            .same_capture(next.recording_options.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipp_protocol::{Encoding, RecordingOptions, VideoFormat};

    #[test]
    fn playback_shortcuts_and_notifications_leave_the_stream_alone() {
        let next = Settings {
            playback_volume: Some(50),
            save_hotkey: "Ctrl+F8".into(),
            recording_options: Some(RecordingOptions {
                recording_sounds: !RecordingOptions::default().recording_sounds,
                ..Default::default()
            }),
            preferences: Some(Preferences {
                budget_gib: 20,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(same_stream(&Settings::default(), &next));
    }

    #[test]
    fn a_failed_audio_switch_cannot_restore_an_old_mix_or_ungated_microphone() {
        let mut current = Settings {
            microphone: "default".into(),
            preferences: Some(Preferences {
                budget_gib: 8,
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut next = Settings {
            desktop_audio: clipp_protocol::APPLICATION_AUDIO.into(),
            microphone: "missing-device".into(),
            preferences: Some(Preferences {
                game_volume: Some(80),
                talk_key: 0xA3,
                ..Default::default()
            }),
            fps: 30,
            ..Default::default()
        };
        assert!(audio_changed(&current, &next, None));
        keep_audio_selection(&mut current, &next);
        assert!(!audio_changed(&current, &next, None));
        assert_eq!(current.fps, 60);
        assert_eq!(current.preferences.as_ref().unwrap().budget_gib, 8);
        next.preferences.as_mut().unwrap().game_volume = None;
        assert!(audio_changed(&current, &next, None));
        keep_audio_selection(&mut current, &next);
        next.preferences.as_mut().unwrap().talk_key = 0xA5;
        assert!(audio_changed(&current, &next, None));
        keep_audio_selection(&mut current, &next);
        let exe = std::path::Path::new("/Games/Pilot");
        next.game_presets.push(clipp_protocol::GamePreset {
            executable: exe.into(),
            microphone: Some(String::new()),
            ..Default::default()
        });
        assert!(!audio_changed(&current, &next, None));
        assert!(audio_changed(&current, &next, Some(exe)));
        keep_audio_selection(&mut current, &next);
        assert!(!audio_changed(&current, &next, Some(exe)));
    }

    #[test]
    fn video_and_mixer_edits_require_a_new_stream() {
        let current = Settings::default();
        let changes: &[fn(&mut Settings)] = &[
            |s| s.target = "display:1".into(),
            |s| s.replay_enabled = true,
            |s| s.fps = 30,
            |s| s.width = 1280,
            |s| s.height = 720,
            |s| s.bitrate_kbps = 5000,
            |s| s.encoder = "software".into(),
            |s| {
                s.encoding = Some(Encoding {
                    format: VideoFormat::Hevc,
                    ..Default::default()
                })
            },
            |s| s.desktop_audio.clear(),
            |s| s.microphone = "default".into(),
            |s| s.recording_options.get_or_insert_default().capture_cursor = false,
            |s| s.preferences.get_or_insert_default().game_volume = Some(80),
            |s| s.preferences.get_or_insert_default().talk_key = 0xA3,
            |s| s.preferences.get_or_insert_default().separate_tracks = true,
        ];
        for change in changes {
            let mut next = current.clone();
            change(&mut next);
            assert!(!same_stream(&current, &next), "{next:?}");
        }
    }
}
