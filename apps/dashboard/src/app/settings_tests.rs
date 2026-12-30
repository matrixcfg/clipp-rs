use super::{Job, Update, bind_dashboard};
use crate::{AppPage, Dashboard, SettingsSection, Store};
use clipp_protocol::{Choice, Command, GamePreset, Settings, Sources, Status, VideoFormat};
use serde_json::{Value, json};
use slint::{ComponentHandle, Model};
use std::sync::mpsc::{self, Receiver};

fn dashboard() -> anyhow::Result<(Dashboard, Receiver<Job>, impl Fn(Update))> {
    let ui = crate::test_dashboard()?;
    let (tx, jobs) = mpsc::sync_channel(1);
    let (updates, rx) = mpsc::channel();
    bind_dashboard(&ui, None, tx, rx);
    let dispatch = ui.clone_strong();
    Ok((ui, jobs, move |update| {
        updates.send(update).unwrap();
        dispatch.invoke_dispatch();
    }))
}

fn status(capture: Value) -> Box<Status> {
    serde_json::from_value(json!({
        "pid": 1, "settings": {}, "capture": capture, "last_event": "",
        "library_revision": 0, "jobs": 0
    }))
    .unwrap()
}

fn next_edit(jobs: &Receiver<Job>) -> (Settings, Settings) {
    let Job::Settings(edit) = jobs.try_recv().unwrap() else {
        panic!("Expected a settings edit")
    };
    *edit
}

#[test]
fn replay_edits_share_the_confirmed_buffer_and_restore_defaults() -> anyhow::Result<()> {
    let (ui, jobs, send) = dashboard()?;
    let store = ui.global::<Store>();
    let mut current = status(json!({"active": true}));
    current.settings.preferences = Some(Default::default());
    current.settings.replay_options = Some(Default::default());
    send(Update::Status(current.clone()));
    let defaults = ui.get_saved_shortcuts();
    assert_eq!(
        (defaults.replay.as_str(), defaults.replay_seconds),
        ("F8", 30)
    );
    assert!(
        defaults.alternate.is_empty() && defaults.third.is_empty() && defaults.fourth.is_empty()
    );
    assert_eq!(
        (
            defaults.alternate_seconds,
            defaults.third_seconds,
            defaults.fourth_seconds
        ),
        (120, 300, 600)
    );
    assert_eq!(store.get_effective_buffer(), 30);

    let mut draft = defaults.clone();
    for (row, key) in [
        (0, ""),
        (4, "Shift+F8"),
        (5, "Ctrl+F8"),
        (6, "Alt+F8"),
        (7, "Ctrl+Shift+F8"),
    ] {
        assert!(draft.set_key(row, key.into()));
    }
    draft.replay_seconds = 42;
    draft.third_seconds = 317;
    ui.set_shortcut_draft(draft.clone());
    store.invoke_save_shortcuts();
    let Job::SaveShortcuts(submitted) = jobs.try_recv()? else {
        panic!("Missing shortcuts")
    };
    submitted.apply(&mut current.settings);
    send(Update::Status(current.clone()));
    send(Update::ShortcutsResult(Ok(())));
    assert_eq!(ui.get_shortcut_draft().copy_key, "Ctrl+Shift+F8");
    assert_eq!(ui.get_replay_duration(), 42);
    assert_eq!(store.get_effective_buffer(), 600);
    ui.invoke_save_clip();
    assert!(matches!(
        jobs.try_recv()?,
        Job::Request(Command::Save { seconds: 42 })
    ));

    store.set_buffer_seconds(93);
    store.invoke_save_settings();
    let (before, after) = next_edit(&jobs);
    draft.fourth = "".into();
    draft.apply(&mut current.settings);
    crate::features::settings::apply_edit(&mut current.settings, &before, after)?;
    send(Update::Status(current.clone()));
    send(Update::SettingsResult(Ok(())));
    assert_eq!(store.get_buffer_seconds(), 93);
    assert_eq!(store.get_effective_buffer(), 317);
    assert_eq!(ui.get_saved_shortcuts(), draft);

    let mut conflict = draft.clone();
    conflict.fourth = conflict.third.clone();
    ui.set_shortcut_draft(conflict);
    store.invoke_save_shortcuts();
    assert!(matches!(jobs.try_recv()?, Job::SaveShortcuts(_)));
    send(Update::ShortcutsResult(Err(
        "Shortcut already in use".into()
    )));
    assert_eq!(ui.get_shortcut_draft(), draft);

    store.invoke_default_shortcuts();
    store.invoke_save_shortcuts();
    let Job::SaveShortcuts(reset) = jobs.try_recv()? else {
        panic!("Missing defaults")
    };
    assert_eq!(reset, defaults);
    reset.apply(&mut current.settings);
    send(Update::Status(current));
    send(Update::ShortcutsResult(Ok(())));
    assert_eq!(ui.get_replay_duration(), 30);
    assert_eq!(store.get_effective_buffer(), 93);
    assert_eq!(ui.get_saved_shortcuts(), defaults);
    Ok(())
}

#[test]
fn rollback_keeps_confirmed_replay_length_and_quality() -> anyhow::Result<()> {
    let (ui, jobs, send) = dashboard()?;
    let store = ui.global::<Store>();
    let check_save = |expected| {
        ui.invoke_save_clip();
        assert!(
            matches!(jobs.try_recv(), Ok(Job::Request(Command::Save { seconds })) if seconds == expected)
        );
    };
    for (global, effective) in [(30, 60), (60, 30)] {
        let mut current = status(json!({
            "active": true, "recording": true, "effective_replay_seconds": effective,
            "effective_quality": "720p · 30 FPS"
        }));
        current.settings.replay_seconds = global;
        send(Update::Status(current.clone()));
        ui.set_quality_index(0);
        store.invoke_save_settings();
        ui.set_quality_index(1);
        store.invoke_save_settings();
        assert_eq!(ui.get_quality_index(), 0);
        let (_, accepted) = next_edit(&jobs);
        check_save(effective);
        assert_eq!(store.get_recording_quality(), "720p · 30 FPS");

        ui.set_quality_index(2);
        store.invoke_save_settings();
        assert_eq!(next_edit(&jobs).0, accepted);
        current.settings = accepted;
        send(Update::Status(current.clone()));
        send(Update::SettingsResult(Ok(())));
        assert_eq!(ui.get_quality_index(), 2);
        send(Update::SettingsResult(Err("Rejected".into())));
        assert_eq!(ui.get_quality_index(), 0);
        check_save(effective);
        assert_eq!(store.get_recording_quality(), "720p · 30 FPS");

        current.capture["effective_quality"] = Value::Null;
        send(Update::Status(current.clone()));
        check_save(effective);
        assert_eq!(store.get_recording_quality(), "1080p · 60 FPS");
        current.capture = json!({"active": true, "recording": true});
        send(Update::Status(current));
        check_save(global);
        assert_eq!(store.get_recording_quality(), "1080p · 60 FPS");
    }
    Ok(())
}

const ARENA: &str = if cfg!(windows) {
    r"C:\Games\Arena.exe"
} else {
    "/games/arena"
};
const OTHER: &str = if cfg!(windows) {
    r"C:\Games\Other.exe"
} else {
    "/games/other"
};

fn arena_status() -> Box<Status> {
    let mut current = status(json!({}));
    current.game_presets = Some(vec![GamePreset {
        executable: ARENA.into(),
        name: "Arena".into(),
        replay_seconds: Some(30),
        ..Default::default()
    }]);
    current
}

// Row 1 is clip length in Recording and frame rate in Video.
fn pick_preset(store: &Store, group: usize, index: i32) {
    let rows = store.get_preset_groups().row_data(group).unwrap().fields;
    let mut row = rows.row_data(1).unwrap();
    row.index = index;
    rows.set_row_data(1, row);
    store.invoke_submit_preset(false);
}

fn next_preset(jobs: &Receiver<Job>) -> GamePreset {
    let Job::Preset(Command::SaveGamePreset { preset }) = jobs.try_recv().unwrap() else {
        panic!("Expected a preset save")
    };
    *preset
}

#[test]
fn preset_queue_rejection_restores_the_last_queued_rows() -> anyhow::Result<()> {
    let (ui, jobs, send) = dashboard()?;
    let store = ui.global::<Store>();
    let mut current = arena_status();
    send(Update::Status(current.clone()));
    ui.set_settings_section(SettingsSection::Presets);
    ui.invoke_navigate(AppPage::Settings);
    store.invoke_edit_preset(ARENA.into(), "Arena".into());
    let rows = || store.get_preset_groups().row_data(0).unwrap().fields;
    let length = || rows().row_data(1).unwrap();
    use slint::platform::Key;
    ui.window().set_size(slint::LogicalSize::new(1170., 760.));
    ui.show()?;
    let focus_length = || {
        ui.click_at(815., 209.);
        ui.press_key(Key::Tab);
        ui.press_key(Key::Tab);
    };
    focus_length();
    ui.press_key(Key::DownArrow);
    ui.press_key(Key::DownArrow);
    let preset = next_preset(&jobs);
    assert_eq!(preset.replay_seconds, Some(60));
    assert_eq!(length().index, 3);
    current.game_presets = Some(vec![preset]);
    send(Update::Status(current));
    send(Update::PresetResult(ARENA.into(), false, Ok(())));
    assert!(!store.get_preset_pending());
    ui.invoke_navigate(AppPage::Settings);
    assert!(jobs.try_recv().is_err());

    focus_length();
    ui.press_key(Key::DownArrow);
    assert_eq!(next_preset(&jobs).replay_seconds, Some(120));
    send(Update::PresetResult(
        ARENA.into(),
        false,
        Err("Rejected".into()),
    ));
    assert_eq!(length().index, 3);
    store.invoke_close_preset();
    assert!(jobs.try_recv().is_err());
    Ok(())
}

#[test]
fn reopened_presets_keep_only_the_latest_pending_save_for_each_game() -> anyhow::Result<()> {
    let (ui, jobs, send) = dashboard()?;
    let store = ui.global::<Store>();
    let mut current = arena_status();
    send(Update::Status(current.clone()));
    let open = |path: &str| store.invoke_edit_preset(path.into(), "".into());
    let fields = |group| store.get_preset_groups().row_data(group).unwrap().fields;
    open(ARENA);
    pick_preset(&store, 0, 3); // 60 seconds
    pick_preset(&store, 0, 4); // queue full
    store.invoke_close_preset();
    let saved = next_preset(&jobs);
    assert_eq!(saved.replay_seconds, Some(60));
    open(&ARENA.to_lowercase());
    assert_eq!(fields(0).row_data(1).unwrap().index, 3);
    current.game_presets = Some(vec![saved]);
    send(Update::Status(current));
    send(Update::PresetResult(ARENA.into(), false, Ok(())));

    pick_preset(&store, 1, 1);
    let first = next_preset(&jobs);
    assert_eq!((first.replay_seconds, first.fps), (Some(60), Some(24)));
    pick_preset(&store, 1, 2);
    assert_eq!(next_preset(&jobs).fps, Some(30));
    store.invoke_close_preset();
    open(OTHER);
    assert_eq!(next_preset(&jobs).executable, std::path::Path::new(OTHER));
    store.invoke_close_preset();

    let reject = |path: &str| {
        send(Update::PresetResult(
            path.into(),
            false,
            Err("Rejected".into()),
        ))
    };
    reject(ARENA);
    open(ARENA);
    assert_eq!(fields(1).row_data(1).unwrap().index, 2);
    reject(ARENA);
    assert!(store.get_preset_pending());
    assert_eq!(fields(1).row_data(1).unwrap().index, 0);
    store.invoke_close_preset();
    open(OTHER);
    assert!(jobs.try_recv().is_err());
    reject(OTHER);
    assert!(store.get_preset_path().is_empty());
    assert!(!store.get_preset_pending());
    open(ARENA);
    assert_eq!(fields(1).row_data(1).unwrap().index, 0);
    assert_eq!(fields(0).row_data(1).unwrap().index, 3);
    Ok(())
}

fn disconnect_with_name_draft(
    store: &Store,
    jobs: &Receiver<Job>,
    send: &impl Fn(Update),
) -> Box<Status> {
    let mut current = arena_status();
    send(Update::Status(current.clone()));
    store.invoke_edit_preset(ARENA.into(), "".into());
    pick_preset(store, 0, 3);
    let saved = next_preset(jobs);
    assert_eq!(saved.replay_seconds, Some(60));
    pick_preset(store, 1, 1);
    pick_preset(store, 1, 2); // queue full
    assert_eq!(next_preset(jobs).fps, Some(24));
    store.set_preset_name("Draft".into());

    // The first save succeeded, but neither post-command status could be read.
    send(Update::Offline("Disconnected".into()));
    send(Update::PresetResult(ARENA.into(), false, Ok(())));
    send(Update::Offline("Disconnected".into()));
    send(Update::PresetResult(
        ARENA.into(),
        false,
        Err("Offline".into()),
    ));
    store.invoke_submit_preset(false); // focus loss while disconnected
    assert!(jobs.try_recv().is_err());
    current.game_presets = Some(vec![saved]);
    current
}

#[test]
fn preset_reconnect_uses_the_saved_length_after_an_offline_failure() -> anyhow::Result<()> {
    let (ui, jobs, send) = dashboard()?;
    ui.show()?;
    let store = ui.global::<Store>();
    let current = disconnect_with_name_draft(&store, &jobs, &send);
    send(Update::Status(current));
    pick_preset(&store, 1, 2);
    let edit = next_preset(&jobs);
    assert_eq!((edit.replay_seconds, edit.fps), (Some(60), Some(30)));
    assert_eq!(edit.name, "Draft");
    store.set_preset_name("Final edit".into());
    ui.window()
        .dispatch_event(slint::platform::WindowEvent::CloseRequested);
    let final_edit = next_preset(&jobs);
    assert_eq!(final_edit.name, "Final edit");
    assert_eq!(final_edit.replay_seconds, Some(60));
    assert!(jobs.try_recv().is_err());
    Ok(())
}

#[test]
fn offline_close_restores_only_the_unsent_name_for_the_reopened_game() -> anyhow::Result<()> {
    let (ui, jobs, send) = dashboard()?;
    let store = ui.global::<Store>();
    let open = |path: &str| store.invoke_edit_preset(path.into(), "".into());
    let mut current = disconnect_with_name_draft(&store, &jobs, &send);
    store.invoke_close_preset();
    assert!(store.get_preset_path().is_empty());
    assert!(jobs.try_recv().is_err());

    let presets = current.game_presets.as_mut().unwrap();
    presets[0].capture_cursor = Some(false);
    presets.push(GamePreset {
        executable: OTHER.into(),
        name: "Other".into(),
        ..Default::default()
    });
    send(Update::Status(current.clone()));
    open(OTHER);
    assert_eq!(store.get_preset_name(), "Other");
    store.invoke_close_preset();
    open(&ARENA.to_lowercase());
    assert!(jobs.try_recv().is_err());
    pick_preset(&store, 1, 2);
    let edit = next_preset(&jobs);
    assert_eq!((edit.replay_seconds, edit.fps), (Some(60), Some(30)));
    assert_eq!(edit.capture_cursor, Some(false));
    assert_eq!(edit.name, "Draft");

    // The draft has now been submitted. A rejection must not bring it back.
    send(Update::Offline("Disconnected".into()));
    send(Update::PresetResult(
        ARENA.into(),
        false,
        Err("Offline".into()),
    ));
    store.invoke_close_preset();
    send(Update::Status(current));
    open(ARENA);
    assert_eq!(store.get_preset_name(), "Arena");
    store.invoke_close_preset();
    assert!(jobs.try_recv().is_err());
    Ok(())
}

#[test]
fn offline_close_forgets_confirmed_names_and_removed_presets() -> anyhow::Result<()> {
    let (ui, jobs, send) = dashboard()?;
    let store = ui.global::<Store>();
    let reopen = || {
        send(Update::Status(arena_status()));
        store.invoke_edit_preset(ARENA.into(), "".into());
        assert_eq!(store.get_preset_name(), "Arena");
        assert!(jobs.try_recv().is_err());
    };
    let close = || {
        store.set_preset_name("Draft".into());
        send(Update::Offline("Disconnected".into()));
        store.invoke_close_preset();
    };
    reopen();
    close();
    let mut renamed = arena_status();
    renamed.game_presets.as_mut().unwrap()[0].name = "Draft".into();
    send(Update::Status(renamed));
    reopen();
    close();
    let mut removed = arena_status();
    removed.game_presets = Some(vec![]);
    send(Update::Status(removed));
    reopen();

    // A removal can succeed without a follow-up status.
    store.invoke_submit_preset(true);
    assert!(matches!(
        jobs.try_recv(),
        Ok(Job::Preset(Command::RemoveGamePreset { .. }))
    ));
    close();
    send(Update::PresetResult(ARENA.into(), true, Ok(())));
    reopen();
    Ok(())
}

#[test]
fn preset_reconnect_preserves_pending_edits_and_only_unsent_names() -> anyhow::Result<()> {
    let (ui, jobs, send) = dashboard()?;
    let store = ui.global::<Store>();
    let mut current = arena_status();
    send(Update::Status(current.clone()));
    store.invoke_edit_preset(ARENA.into(), "".into());
    pick_preset(&store, 0, 3);
    let saved = next_preset(&jobs);
    pick_preset(&store, 1, 1);
    assert_eq!(next_preset(&jobs).fps, Some(24));
    store.set_preset_name("New draft".into());
    send(Update::Offline("Disconnected".into()));
    send(Update::PresetResult(ARENA.into(), false, Ok(())));
    current.game_presets = Some(vec![saved]);
    send(Update::Status(current.clone()));
    let fps = || {
        store
            .get_preset_groups()
            .row_data(1)
            .unwrap()
            .fields
            .row_data(1)
            .unwrap()
            .index
    };
    assert_eq!(fps(), 1);
    let reject = || {
        send(Update::PresetResult(
            ARENA.into(),
            false,
            Err("Rejected".into()),
        ))
    };
    reject();
    assert_eq!(fps(), 0);
    assert_eq!(store.get_preset_name(), "New draft");
    store.invoke_submit_preset(false);
    assert_eq!(next_preset(&jobs).name, "New draft");
    send(Update::Offline("Disconnected".into()));
    reject();
    send(Update::Status(current.clone())); // unchanged since the last confirmed status
    assert_eq!(store.get_preset_name(), "Arena");
    send(Update::Offline("Disconnected".into()));
    current.game_presets = Some(vec![]);
    send(Update::Status(current));
    assert!(store.get_preset_path().is_empty());
    store.invoke_close_preset();
    assert!(jobs.try_recv().is_err());
    Ok(())
}

#[test]
fn saved_encoder_and_format_can_be_reselected_across_acknowledgement() -> anyhow::Result<()> {
    let (ui, jobs, send) = dashboard()?;
    let store = ui.global::<Store>();
    let mut saved = status(json!({}));
    saved.settings.encoder = "qsv".into();
    saved.settings.encoding = Some(clipp_protocol::Encoding {
        format: VideoFormat::HevcHdr,
        ..Default::default()
    });
    send(Update::Status(saved.clone()));
    let encoder = ui.get_encoder_index();
    let format = store.get_format_index();
    for acknowledge_first in [false, true] {
        ui.set_encoder_index(1);
        store.set_format_index(0);
        store.invoke_save_settings();
        let mut next = saved.clone();
        next.settings = next_edit(&jobs).1;
        assert_eq!(next.settings.encoder, "software");
        assert_eq!(next.settings.encoding.unwrap().format, VideoFormat::H264);
        if acknowledge_first {
            send(Update::Status(next.clone()));
            send(Update::SettingsResult(Ok(())));
        }
        let encoders = store.get_encoder_options().row_count() as i32;
        let formats = store.get_format_options().row_count() as i32;
        for (i, j) in [(-1, -1), (encoders, formats)] {
            ui.set_encoder_index(i);
            store.set_format_index(j);
            store.invoke_save_settings();
            assert!(jobs.try_recv().is_err());
        }
        ui.set_encoder_index(encoder);
        store.set_format_index(format);
        store.invoke_save_settings();
        assert_eq!(next_edit(&jobs).1, saved.settings);
        if !acknowledge_first {
            send(Update::Status(next));
            send(Update::SettingsResult(Ok(())));
        }
        send(Update::Status(saved.clone()));
        send(Update::SettingsResult(Ok(())));
    }
    Ok(())
}

#[test]
fn an_appended_encoder_round_trips_without_an_encoding_block() -> anyhow::Result<()> {
    use crate::features::settings::{populate, read};
    let ui = crate::test_dashboard()?;
    let mut sources = Sources::default();
    let original = Settings {
        encoder: if cfg!(windows) { "vaapi" } else { "qsv" }.into(),
        ..Default::default()
    };
    let choices = populate(&ui, &original, &mut sources);
    let index = ui.get_encoder_index();
    ui.set_encoder_index(1);
    let changed = read(&ui, original.clone(), &sources, &choices);
    assert_eq!(changed.encoder, "software");
    ui.set_encoder_index(index);
    assert_eq!(read(&ui, changed, &sources, &choices), original);
    Ok(())
}

#[test]
fn preset_audio_labels_follow_sources_without_another_status() -> anyhow::Result<()> {
    let (ui, jobs, send) = dashboard()?;
    let store = ui.global::<Store>();
    let choice = |id: &str, label: &str| Choice {
        id: id.into(),
        label: label.into(),
    };
    let mut devices = Sources {
        microphones: vec![choice("", "Aus"), choice("mic", "Mikrofon")],
        desktop_audio: vec![choice("default", "Lautsprecher"), choice("", "Aus")],
        ..Default::default()
    };
    let current = status(json!({"preset_microphone": "mic", "preset_system_audio": "default"}));
    send(Update::Status(current.clone()));
    assert_eq!(store.get_preset_mic_label(), "Preset device");
    send(Update::Sources(devices.clone()));
    assert_eq!(store.get_preset_mic_label(), "Mikrofon");
    assert_eq!(store.get_preset_system_label(), "Lautsprecher");
    devices.microphones.reverse();
    devices.microphones[0].label = "Headset".into();
    send(Update::Sources(devices.clone()));
    assert_eq!(store.get_preset_mic_label(), "Headset");
    send(Update::Sources(Sources::default()));
    send(Update::Status(current));
    assert_eq!(store.get_preset_mic_label(), "Preset device");
    assert_eq!(store.get_preset_system_label(), "Preset device");
    send(Update::Status(status(json!({"preset_microphone": ""}))));
    assert_eq!(store.get_preset_mic_label(), "Off");
    send(Update::Sources(devices));
    assert_eq!(store.get_preset_mic_label(), "Aus");
    assert_eq!(store.get_preset_system_label(), "");
    send(Update::Status(status(json!({}))));
    assert_eq!(store.get_preset_mic_label(), "");
    assert!(jobs.try_recv().is_err());
    Ok(())
}
