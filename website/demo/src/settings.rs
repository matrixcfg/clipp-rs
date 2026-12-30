use super::*;

fn defaults() -> Shortcuts {
    Shortcuts {
        replay: "F8".into(),
        replay_seconds: 30,
        alternate_seconds: 120,
        third_seconds: 300,
        fourth_seconds: 600,
        bookmark: "F8".into(),
        session: "Alt+F7".into(),
        screenshot: "F7".into(),
        ..Default::default()
    }
}

fn apply_shortcuts(ui: &Dashboard, shortcuts: Shortcuts) {
    let keycaps = |chord: &str| {
        if chord.is_empty() {
            ModelRc::default()
        } else {
            strings(&chord.split('+').collect::<Vec<_>>())
        }
    };
    ui.set_save_keycaps(keycaps(&shortcuts.replay));
    ui.set_session_keycaps(keycaps(&shortcuts.session));
    ui.set_clip_shortcut_display(shortcuts.replay.clone());
    ui.set_session_shortcut_display(shortcuts.session.clone());
    ui.set_replay_duration(shortcuts.replay_seconds);
    ui.set_saved_shortcuts(shortcuts);
    update_buffer(ui);
}

fn update_buffer(ui: &Dashboard) {
    let store = ui.global::<Store>();
    let shortcuts = ui.get_saved_shortcuts();
    let mut length = shortcuts.replay_seconds.max(store.get_buffer_seconds());
    for (key, seconds) in [
        (shortcuts.alternate, shortcuts.alternate_seconds),
        (shortcuts.third, shortcuts.third_seconds),
        (shortcuts.fourth, shortcuts.fourth_seconds),
    ] {
        if !key.is_empty() {
            length = length.max(seconds);
        }
    }
    store.set_effective_buffer(length);
}

fn select_mode(ui: &Dashboard, mode: i32) {
    let store = ui.global::<Store>();
    let target = match mode {
        0 => "Primary display",
        1 => "Automatically detect a game",
        _ => library::RACING_GAME,
    };
    store.set_mode_targets(strings(&[target]));
    store.set_mode_indices([0].as_slice().into());
    store.set_mode_index(0);
    store.set_automatic_game(mode == 1);
    ui.set_capture_source(
        if mode == 1 {
            library::RACING_GAME
        } else {
            target
        }
        .into(),
    );
    ui.set_source_is_window(mode != 0);
}

pub fn connect(ui: &Dashboard) {
    let store = ui.global::<Store>();
    ui.set_app_version("Browser preview".into());
    ui.set_update(UpdateView {
        status: "Updates are available in the Windows app.".into(),
        ..Default::default()
    });
    apply_shortcuts(ui, defaults());
    ui.set_buffer_active(true);
    ui.set_can_save(true);
    ui.set_status_title("Sample library".into());
    ui.set_quality_options(strings(&[
        "5 Mbps", "10 Mbps", "15 Mbps", "20 Mbps", "30 Mbps", "50 Mbps", "100 Mbps",
    ]));
    ui.set_system_index(1);
    store.set_has_screenshot_support(true);
    store.set_has_quick_preview(true);
    store.set_has_recording_options(true);
    store.set_has_preferences(true);
    store.set_has_replay_options(true);
    store.set_has_encoding(true);
    store.set_encoder_options(strings(&[
        "Automatic",
        "Software",
        "NVIDIA NVENC",
        "Intel Quick Sync",
        "AMD AMF",
    ]));
    store.set_decoder_name("Windows".into());
    store.set_has_push_to_talk(true);
    store.set_manual_update_help("Updates are available in the desktop app.".into());
    store.set_active_system_audio("Default output".into());
    store.set_recording_quality("1080p · 60 FPS".into());
    store.set_format_options(strings(&["H.264", "HEVC", "AV1"]));
    store.set_audio_rate_options(strings(&["160 kbps", "256 kbps", "320 kbps"]));
    store.set_audio_rate_index(1);
    store.set_storage_folder("Sample library".into());
    store.set_detected_game_icon(library::racing_icon());
    store.set_source_mode(1);
    select_mode(ui, 1);

    let weak = ui.as_weak();
    store.on_select_mode(move |mode| select_mode(&weak.unwrap(), mode));
    let weak = ui.as_weak();
    store.on_save_settings(move || {
        let ui = weak.unwrap();
        let store = ui.global::<Store>();
        let option = |options: ModelRc<SharedString>, index: i32| {
            options.row_data(index as usize).unwrap_or_default()
        };
        let size = option(ui.get_size_options(), ui.get_size_index());
        let fps = option(ui.get_fps_options(), ui.get_fps_index());
        store.set_recording_quality(format!("{size} · {fps}").into());
        store.set_active_system_audio(option(ui.get_system_options(), ui.get_system_index()));
        store.set_active_microphone(ui.get_mic_index());
        update_buffer(&ui);
    });
    let weak = ui.as_weak();
    store.on_quick_microphone(move |index| {
        let ui = weak.unwrap();
        ui.set_mic_index(index);
        ui.global::<Store>().set_active_microphone(index);
    });
    let weak = ui.as_weak();
    ui.on_toggle_buffer(move || {
        let ui = weak.unwrap();
        ui.set_buffer_active(!ui.get_buffer_active());
        ui.set_can_save(ui.get_buffer_active());
    });
    let weak = ui.as_weak();
    store.on_default_shortcuts(move || weak.unwrap().set_shortcut_draft(defaults()));
    let weak = ui.as_weak();
    store.on_save_shortcuts(move || {
        let ui = weak.unwrap();
        apply_shortcuts(&ui, ui.get_shortcut_draft());
    });
    let weak = ui.as_weak();
    store.on_record_shortcut(move |row| {
        if row >= 0 {
            desktop_only(&weak.unwrap())
        }
    });
    // The preview never requests screen, microphone, disk or global keyboard access.
    let unavailable = || {
        let weak = ui.as_weak();
        move || desktop_only(&weak.unwrap())
    };
    ui.on_toggle_session(unavailable());
    ui.on_save_clip(unavailable());
    ui.on_take_screenshot(unavailable());
    store.on_refresh_capture_sources(unavailable());
    store.on_refresh_sources(unavailable());
    store.on_choose_folder(unavailable());
    store.on_test_mic(unavailable());
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    fn demo() -> Dashboard {
        i_slint_backend_testing::init_no_event_loop();
        let ui = Dashboard::new().unwrap();
        ui.set_connected(true);
        connect(&ui);
        slint::platform::update_timers_and_animations();
        ui
    }

    #[test]
    fn clearing_and_restoring_shortcuts_updates_titlebar_hints_and_keycaps() {
        let ui = demo();
        let store = ui.global::<Store>();
        let save = |replay: &str, session: &str| {
            ui.set_shortcut_draft(Shortcuts {
                replay: replay.into(),
                session: session.into(),
                ..ui.get_shortcut_draft()
            });
            store.invoke_save_shortcuts();
        };
        let check = |replay: &str, session: &str, save_keys: &[&str], session_keys: &[&str]| {
            let saved = ui.get_saved_shortcuts();
            assert_eq!(saved.replay, replay);
            assert_eq!(saved.session, session);
            assert_eq!(ui.get_save_keycaps().iter().collect::<Vec<_>>(), save_keys);
            assert_eq!(
                ui.get_session_keycaps().iter().collect::<Vec<_>>(),
                session_keys
            );
            assert_eq!(ui.get_clip_shortcut_display(), replay);
            assert_eq!(ui.get_session_shortcut_display(), session);
        };
        check("F8", "Alt+F7", &["F8"], &["Alt", "F7"]);
        save("", "Alt+F7");
        check("", "Alt+F7", &[], &["Alt", "F7"]);
        save("", "");
        check("", "", &[], &[]);
        assert_eq!(ui.get_saved_shortcuts().bookmark, "F8");
        save("F8", "");
        check("F8", "", &["F8"], &[]);
        save("Ctrl+F9", "F6");
        check("Ctrl+F9", "F6", &["Ctrl", "F9"], &["F6"]);

        store.invoke_default_shortcuts();
        store.invoke_save_shortcuts();
        check("F8", "Alt+F7", &["F8"], &["Alt", "F7"]);
    }

    #[test]
    fn demo_sources_allow_game_filters_without_native_pickers() {
        let ui = demo();
        library::connect(&ui);
        let store = ui.global::<Store>();
        assert_eq!(ui.get_system_options().row_count(), 2);
        for mode in 0..=2 {
            store.set_source_mode(mode);
            store.invoke_select_mode(mode);
            for index in 0..ui.get_system_options().row_count() {
                ui.set_system_index(index as i32);
                store.invoke_save_settings();
                assert!(store.get_app_audio_index() < 0);
                assert!(!store.get_supports_games());
            }
        }
        store.invoke_toggle_game_filter(library::RACING_GAME.into());
        assert!(ui.get_library_filtered());
        store.invoke_toggle_game_filter(library::RACING_GAME.into());
        assert!(!ui.get_library_filtered());
    }
}
