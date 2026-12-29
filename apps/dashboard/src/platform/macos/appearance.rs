use crate::{Dashboard, Store};
use slint::ComponentHandle;

pub(crate) fn configure(ui: &Dashboard) {
    let store = ui.global::<Store>();
    let system = std::env::var_os("CLIPP_SYSTEM_TITLEBAR").is_none_or(|v| v != "0");
    ui.set_integrated_frame(!system);
    store.set_system_titlebar(system);
    store.set_has_quit_action(true);
    store.set_has_push_to_talk(true);
    store.set_right_alt_name("right Option".into());
    store.set_supports_app_tracks(true);
    store.set_audio_apps_label("Running apps".into());
    store.set_capture_access_help(
        "To list windows, select Refresh sources. If macOS asks, allow Screen & System Audio Recording.".into(),
    );
    store.set_shortcut_help(
        "Select a shortcut and press a letter, digit or F1–F20 (except F12). You can hold Ctrl, Option, Shift or Cmd. Esc cancels recording. Clear a shortcut to turn it off. Changes apply immediately.".into(),
    );
    store.set_hdr_help(
        "Use an HDR source on Apple silicon. HDR playback requires a compatible decoder and display.".into(),
    );
    store.set_decoder_name("AVFoundation".into());
    store.set_manual_update_help(
        "Install the app from a disk image in Applications to enable updates.".into(),
    );
}

#[test]
fn mac_audio_settings_preserve_the_selected_modifier() -> anyhow::Result<()> {
    use crate::{AppPage, SettingsSection, features::settings};
    use clipp_protocol::{Choice, Preferences, Settings, Sources};
    let ui = crate::test_dashboard()?;
    let store = ui.global::<Store>();
    ui.window().set_size(slint::LogicalSize::new(1170., 900.));
    ui.set_connected(true);
    ui.set_library_ready(true);
    store.set_page(AppPage::Settings);
    store.set_settings_section(SettingsSection::Audio);
    store.set_has_push_to_talk(true);
    store.set_has_presets(true);
    store.set_supports_games(true);
    // Keep the baseline independent of the platform running this headless test.
    ui.set_integrated_frame(true);
    store.set_system_titlebar(false);
    let mut base = Settings {
        session_hotkey: "Alt+F7".into(),
        preferences: Some(Preferences {
            talk_key: 0xa5,
            audio_tracks: clipp_protocol::AudioTracks::Separate,
            alternate_seconds: 30,
            ..Default::default()
        }),
        recording_options: Some(Default::default()),
        encoding: Some(Default::default()),
        microphone: "default".into(),
        ..Default::default()
    };
    let device = |id: &str, label: &str| Choice {
        id: id.into(),
        label: label.into(),
    };
    let mut sources = Sources {
        targets: vec![device("display:0", "Display 1")],
        desktop_audio: vec![device("", "Off"), device("default", "System audio")],
        microphones: vec![device("", "Off"), device("default", "Default microphone")],
        ..Default::default()
    };
    let choices = settings::populate(&ui, &base, &mut sources);
    settings::populate_shortcuts(&ui, &base, (&base).into());
    ui.show()?;
    let snapshot = |label: &str| -> anyhow::Result<()> {
        let frame = ui.window().take_snapshot()?;
        if let Some(dir) = std::env::var_os("CLIPP_TEST_MACOS_PNG") {
            image::save_buffer(
                std::path::PathBuf::from(dir).join(format!("{label}.png")),
                frame.as_bytes(),
                frame.width(),
                frame.height(),
                image::ColorType::Rgba8,
            )?;
        }
        Ok(())
    };
    assert_eq!(store.get_right_alt_name(), "right Alt");
    snapshot("audio-before")?;
    store.set_settings_section(SettingsSection::Capture);
    snapshot("capture-before")?;
    configure(&ui);
    base.session_hotkey = "Option+F7".into();
    settings::populate_shortcuts(&ui, &base, (&base).into());
    assert_eq!(ui.get_session_shortcut_display(), "Option+F7");
    // The native system frame lives outside Slint's client-area snapshot.
    assert_eq!(
        store.get_system_titlebar(),
        std::env::var_os("CLIPP_SYSTEM_TITLEBAR").is_none_or(|v| v != "0")
    );
    assert_eq!(store.get_right_alt_name(), "right Option");
    assert_eq!(store.get_audio_apps_label(), "Running apps");
    assert_eq!(store.get_talk_index(), 2);
    snapshot("capture-macos")?;
    store.set_settings_section(SettingsSection::Audio);
    let updated = settings::read(&ui, base.clone(), &sources, &choices);
    assert_eq!(updated.preferences, base.preferences);
    assert_eq!(updated.microphone, base.microphone);
    sources.desktop_audio.push(device(
        clipp_protocol::APPLICATION_AUDIO,
        "Selected applications",
    ));
    base.desktop_audio = clipp_protocol::APPLICATION_AUDIO.into();
    base.preferences.as_mut().unwrap().audio_tracks = clipp_protocol::AudioTracks::PerApplication;
    let choices = settings::populate(&ui, &base, &mut sources);
    assert!(store.get_supports_app_tracks());
    assert_eq!(store.get_audio_track_mode(), 2);
    snapshot("audio-macos")?;
    let updated = settings::read(&ui, base.clone(), &sources, &choices);
    assert_eq!(updated.preferences, base.preferences);
    Ok(())
}
