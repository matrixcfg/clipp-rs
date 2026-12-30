use super::{App, message};
use crate::{Dashboard, Shortcuts, features::settings, platform::client::Job};
use clipp_protocol::{Choice, Command, MACOS_LOGIN_APPROVAL_NOTICE, Sources, Status};
use slint::{ComponentHandle, SharedString};

#[derive(Default)]
pub(super) struct PresetDevice {
    id: Option<String>,
    // The form appends placeholders after the devices reported by the recorder.
    reported: usize,
}

impl PresetDevice {
    fn label(&self, choices: &[Choice]) -> SharedString {
        let Some(id) = self.id.as_deref() else {
            return SharedString::default();
        };
        let fallback = if id.is_empty() {
            "Off"
        } else {
            "Preset device"
        };
        choices
            .iter()
            .take(self.reported)
            .find(|c| c.id == id)
            .map_or(fallback, |c| c.label.as_str())
            .into()
    }
}

impl App {
    // Keep the latest queued choice visible across intermediate recorder replies.
    // Capture readiness and clip saving still follow confirmed status only.
    fn sync_pending_settings(&self, ui: &Dashboard) {
        let selected = self.submitted_settings.as_ref().or(self.settings.as_ref());
        ui.set_buffer_active(ui.get_connected() && selected.is_some_and(|s| s.replay_enabled));
        let acceleration = selected.and_then(|s| s.dashboard_hardware_acceleration);
        let store = ui.global::<crate::Store>();
        store.set_has_hardware_acceleration(acceleration.is_some());
        store.set_hardware_acceleration(acceleration.unwrap_or(false));
        let theme = selected.and_then(|s| s.theme);
        store.set_has_theme(theme.is_some());
        crate::platform::frame::set_theme(ui, theme.unwrap_or_default());
    }

    pub(super) fn toggle_hardware_acceleration(&mut self, ui: &Dashboard) {
        if let Some(base) = self.submitted_settings.as_ref().or(self.settings.as_ref())
            && let Some(enabled) = base.dashboard_hardware_acceleration
        {
            let mut next = base.clone();
            next.dashboard_hardware_acceleration = Some(!enabled);
            self.submit_settings(ui, next);
        }
    }

    pub(super) fn select_theme(&mut self, ui: &Dashboard, index: i32) {
        use clipp_protocol::AppTheme;
        let choices = [AppTheme::Default, AppTheme::OhneB, AppTheme::Oled];
        if let Some(&theme) = choices.get(index as usize)
            && let Some(base) = self.submitted_settings.as_ref().or(self.settings.as_ref())
            && base.theme.is_some()
        {
            let mut next = base.clone();
            next.theme = Some(theme);
            self.submit_settings(ui, next);
        }
    }

    pub(super) fn toggle_buffer(&mut self, ui: &Dashboard) {
        if let Some(base) = self.submitted_settings.as_ref().or(self.settings.as_ref()) {
            if !base.replay_enabled && self.capture_target(ui).is_none() {
                return;
            }
            let mut next = base.clone();
            next.replay_enabled = !base.replay_enabled;
            self.submit_settings(ui, next);
        }
    }

    pub(super) fn capture_target(&self, ui: &Dashboard) -> Option<&str> {
        if self.pending_settings > 0 {
            message(ui, "Wait for the recorder to save the capture settings");
        } else if ui.get_connected()
            && let Some(current) = &self.settings
            && settings::confirmed_target(ui, &self.sources, &current.target)
        {
            return Some(&current.target);
        } else {
            message(ui, "Choose a capture source in Settings first");
        }
        None
    }

    pub(super) fn save_clip(&self, ui: &Dashboard) {
        if self.settings.is_some() {
            self.request(
                ui,
                Command::Save {
                    seconds: ui.get_replay_duration() as u32,
                },
            );
        }
    }

    pub(super) fn toggle_session(&self, ui: &Dashboard) {
        if ui.get_session_active() {
            self.request(ui, Command::StopSession);
        } else if let Some(target) = self.capture_target(ui) {
            self.request(
                ui,
                Command::StartSession {
                    expected_target: Some(target.into()),
                },
            );
        }
    }

    pub(super) fn take_screenshot(&self, ui: &Dashboard) {
        if let Some(target) = self.capture_target(ui) {
            self.request(
                ui,
                Command::Screenshot {
                    expected_target: Some(target.into()),
                },
            );
        }
    }

    pub(super) fn update_status(
        &mut self,
        ui: &Dashboard,
        status: Status,
        command_error: Option<&str>,
    ) {
        let fresh = !ui.get_connected();
        let active = status.capture["active"].as_bool().unwrap_or(false);
        let game = status.capture["game"].as_str().unwrap_or_default();
        let store = ui.global::<crate::Store>();
        store.set_remembered_display(status.capture["remembered_display"] == true);
        let autostart = login_item_checked(&status.capture);
        store.set_has_autostart(autostart.is_some());
        store.set_start_at_login(autostart.unwrap_or(false));
        let new_storage_warning = update_storage(&store, &status);
        store.set_game_filter_limit(
            status.capture["max_filter_games"]
                .as_u64()
                .unwrap_or(1)
                .clamp(1, clipp_protocol::MAX_FILTER_GAMES as u64) as i32,
        );
        store.set_supports_games(status.capture["game_detection"].as_bool().unwrap_or(false));
        if game != store.get_detected_game().as_str() {
            store.set_detected_game(game.into());
            let icon = status.capture["game_icon"]
                .as_str()
                .and_then(|p| slint::Image::load_from_path(std::path::Path::new(p)).ok());
            store.set_detected_game_icon(if game.is_empty() {
                slint::Image::default()
            } else {
                icon.unwrap_or_else(|| store.get_fallback_game_icon())
            });
        }
        self.preset_status(ui, status.game_presets);
        store.set_detected_executable(
            status.capture["game_executable"]
                .as_str()
                .unwrap_or_default()
                .into(),
        );
        store.set_active_preset(
            status.capture["active_preset"]
                .as_str()
                .unwrap_or_default()
                .into(),
        );
        let off = status.capture["preset_mode"] == "off";
        store.set_preset_off(off);
        self.preset_microphone.id = status.capture["preset_microphone"]
            .as_str()
            .map(str::to_owned);
        self.preset_system_audio.id = status.capture["preset_system_audio"]
            .as_str()
            .map(str::to_owned);
        self.refresh_preset_labels(ui);
        let recording = status.capture["recording"].as_bool().unwrap_or(false);
        let replay = status.settings.replay_enabled;
        ui.set_connecting(false);
        ui.set_connected(true);
        ui.set_session_active(recording);
        ui.set_can_save(active && (replay || recording));
        let title = if recording {
            "Recording session"
        } else if off {
            "Recording is off for this game"
        } else if active && replay {
            "Replay buffer active"
        } else if status.settings.target == clipp_protocol::AUTO_GAME && game.is_empty() {
            "Waiting for a game"
        } else if replay && status.settings.target == clipp_protocol::AUTO_GAME {
            "Replay paused"
        } else if replay {
            "Starting replay buffer"
        } else {
            "Ready to capture"
        };
        ui.set_status_title(title.into());
        if self.settings.is_none() {
            let volume = status.settings.playback_volume.unwrap_or(100);
            store.set_playback_volume(i32::from(volume));
            if volume > 0 {
                self.last_audible_volume = volume;
            }
        }
        if fresh {
            // A write can succeed even when its follow-up status was lost.
            self.reconcile_preset_editor(&store);
            message(ui, "");
            if let Some(id) = self.pending_clip.take() {
                self.open(ui, &id);
            }
        }
        // The prompt can arrive through a command reply or a retained recorder event.
        let mut event = status.last_event;
        if status.capture["start_at_login_pending"] == false {
            if event == MACOS_LOGIN_APPROVAL_NOTICE {
                event.clear();
            }
            if ui.get_message().as_str() == MACOS_LOGIN_APPROVAL_NOTICE {
                message(ui, "");
            }
        }
        if event != self.last_event && command_error != Some(event.as_str()) && needs_notice(&event)
        {
            message(ui, event.as_str());
        }
        if let Some(warning) = new_storage_warning {
            message(ui, warning);
        }
        self.render_status(ui, status.pid, status.render);
        self.last_event = event;
        self.show_update(ui, status.update, fresh);

        let shortcuts = Shortcuts::from(&status.settings);
        if fresh || shortcuts != ui.get_saved_shortcuts() {
            if let Some(old) = &mut self.settings {
                // A shortcut-only update must preserve unsaved capture form edits.
                shortcuts.apply(old);
            }
            settings::populate_shortcuts(ui, &status.settings, shortcuts);
        }
        if let Some(old) = &mut self.settings
            && self.pending_settings == 0
            && old.microphone != status.settings.microphone
        {
            let store = ui.global::<crate::Store>();
            let follows_saved = ui.get_mic_index() == store.get_active_microphone();
            settings::active_sources(ui, &status.settings, &self.sources);
            if follows_saved {
                ui.set_mic_index(store.get_active_microphone());
            }
            old.microphone.clone_from(&status.settings.microphone);
        }
        let refresh_settings = fresh
            || self.settings.as_mut().is_none_or(|old| {
                old.replay_enabled = replay;
                *old != status.settings
            });
        let current = self.settings.insert(status.settings);
        if refresh_settings {
            if self.pending_settings == 0 {
                self.settings_choices = settings::populate(ui, current, &mut self.sources);
            } else {
                settings::capture_caption(ui, current, &self.sources);
            }
            // Populating the form can append a row for a missing saved device.
            settings::active_sources(ui, current, &self.sources);
        }
        // Save follows the active preset, even when a rejected edit repopulates the form.
        let seconds = status.capture["effective_replay_seconds"]
            .as_u64()
            .unwrap_or(u64::from(current.replay_seconds));
        ui.set_replay_duration(seconds as i32);
        store.set_effective_buffer(current.replay_buffer_for(seconds as u32) as i32);
        store.set_recording_quality(status.capture["effective_quality"].as_str().map_or_else(
            || format!("{}p · {} FPS", current.height, current.fps).into(),
            Into::into,
        ));
        self.sync_pending_settings(ui);
    }

    pub(super) fn refresh_sources(&mut self, ui: &Dashboard, force: bool) {
        if (force
            || self
                .sources_checked
                .is_none_or(|t| t.elapsed().as_secs() >= 10))
            && self.send(ui, Job::Sources)
        {
            self.sources_checked = Some(std::time::Instant::now());
        }
    }

    pub(super) fn update_sources(&mut self, ui: &Dashboard, sources: Sources) {
        self.sources_checked = Some(std::time::Instant::now());
        self.preset_microphone.reported = sources.microphones.len();
        self.preset_system_audio.reported = sources.desktop_audio.len();
        if let Some(settings) = &self.settings {
            // A missing row must use the same fallback as save_settings. An intermediate
            // quick microphone reply can differ from the form's last submission.
            let form = self.submitted_settings.as_ref().unwrap_or(settings);
            settings::update_sources(ui, settings, &form.microphone, &mut self.sources, sources);
        } else {
            self.sources = sources;
        }
        self.refresh_preset_labels(ui);
    }

    fn refresh_preset_labels(&self, ui: &Dashboard) {
        let store = ui.global::<crate::Store>();
        store.set_preset_mic_label(self.preset_microphone.label(&self.sources.microphones));
        store.set_preset_system_label(self.preset_system_audio.label(&self.sources.desktop_audio));
    }

    pub(super) fn save_settings(&mut self, ui: &Dashboard) {
        if let Some(base) = self.submitted_settings.as_ref().or(self.settings.as_ref()) {
            self.submit_settings(
                ui,
                settings::read(ui, base.clone(), &self.sources, &self.settings_choices),
            );
        }
    }

    pub(super) fn microphone_queued(ui: &Dashboard, index: i32) {
        let store = ui.global::<crate::Store>();
        store.set_requested_microphone(index);
        store.set_pending_microphones(store.get_pending_microphones() + 1);
    }

    pub(super) fn submit_settings(&mut self, ui: &Dashboard, next: clipp_protocol::Settings) {
        let Some(base) = self.submitted_settings.as_ref().or(self.settings.as_ref()) else {
            return;
        };
        if *base == next {
            return;
        }
        if let Err(e) = next.validate() {
            message(ui, e.to_string());
        } else if self.send(ui, Job::Settings(Box::new((base.clone(), next.clone())))) {
            if base.microphone != next.microphone {
                Self::microphone_queued(ui, ui.get_mic_index());
            }
            self.pending_settings += 1;
            self.submitted_settings = Some(next);
            self.sync_pending_settings(ui);
            return;
        }
        self.settings_choices = settings::populate(ui, base, &mut self.sources);
        // The form may roll back to a queued edit. Labels follow the recorder.
        if let Some(current) = &self.settings {
            settings::active_sources(ui, current, &self.sources);
        }
    }

    pub(super) fn settings_result(&mut self, ui: &Dashboard, result: Result<(), String>) {
        self.pending_settings -= 1;
        if self.pending_settings == 0 {
            let submitted = self.submitted_settings.take();
            self.sync_pending_settings(ui);
            if let Some(current) = &self.settings
                && (result.is_err() || Some(current) != submitted.as_ref())
            {
                self.settings_choices = settings::populate(ui, current, &mut self.sources);
                settings::active_sources(ui, current, &self.sources);
            }
        }
        if let Err(e) = result {
            message(ui, e);
        }
    }

    pub(super) fn save_shortcuts(&self, ui: &Dashboard) {
        if ui.get_connected() && !ui.get_shortcuts_pending() {
            if self.send(ui, Job::SaveShortcuts(ui.get_shortcut_draft())) {
                ui.set_shortcuts_pending(true);
            } else {
                ui.set_shortcut_draft(ui.get_saved_shortcuts());
            }
        }
    }
}

fn login_item_checked(capture: &serde_json::Value) -> Option<bool> {
    // The switch removes a registration even while macOS still requires approval.
    let enabled = capture["start_at_login"].as_bool()?;
    Some(enabled || capture["start_at_login_pending"] == true)
}

fn storage_size(bytes: Option<u64>, suffix: &str) -> String {
    match bytes {
        None => String::new(),
        Some(0) => format!("0 B {suffix}"),
        Some(n) => format!("{} {suffix}", crate::features::library::file_size(n)),
    }
}

// Show how much of the space available to the library is occupied by saved media.
// A missing disk reading or a zero total cannot be represented as a percentage.
fn storage_fraction(used: Option<u64>, free: Option<u64>) -> Option<f32> {
    let used = used? as f64;
    let total = used + free? as f64;
    (total > 0.0).then(|| (used / total) as f32)
}

fn update_storage(store: &crate::Store<'_>, status: &Status) -> Option<&'static str> {
    let capture = &status.capture;
    store.set_library_path(
        capture["library_folder"]
            .as_str()
            .unwrap_or_default()
            .into(),
    );
    let used = capture["library_bytes"].as_u64();
    let free = capture["available_bytes"].as_u64();
    store.set_storage_used(storage_size(used, "used").into());
    store.set_storage_free(storage_size(free, "free").into());
    store.set_storage_fraction(storage_fraction(used, free).unwrap_or(-1.0));
    let warning = if capture["storage_disconnected"] == true {
        "Recording folder disconnected. Reconnect it or choose another folder."
    } else if free.is_some_and(|n| n < 512 << 20) {
        "Recording drive is low on space."
    } else {
        ""
    };
    let changed = store.get_storage_warning() != warning;
    store.set_storage_warning(warning.into());
    (changed && !warning.is_empty()).then_some(warning)
}

fn needs_notice(event: &str) -> bool {
    if event.starts_with("Saved ") {
        return event.contains("Storage limit");
    }
    !matches!(
        event,
        "" | "Ready"
            | "Capture settings saved"
            | "Saving replay"
            | "Session bookmarked"
            | "Session bookmarked. Saving replay"
            | "Taking screenshot"
            | "Session recording"
            | "Finalizing session"
            | "Library job queued"
            | "Favorites updated"
            | "Moved to Trash"
            | "Restored from Trash"
            | "Deleted from Trash"
            | "Original file exported"
            | "Import complete"
            | "Already in the library"
    )
}

#[cfg(test)]
mod tests {
    use super::{Dashboard, Job, login_item_checked, settings, storage_fraction, storage_size};
    use crate::{AppPage, SettingsSection, Store, Theme, app, platform::client::Update};
    use clipp_protocol::{AppTheme, Choice, Settings, Sources, Status};
    use slint::{ComponentHandle, platform::Key};
    use std::sync::mpsc;

    fn dashboard(section: SettingsSection) -> anyhow::Result<Dashboard> {
        let ui = crate::test_dashboard()?;
        ui.window().set_size(slint::LogicalSize::new(1170., 760.));
        ui.set_connected(true);
        let store = ui.global::<Store>();
        store.set_page(AppPage::Settings);
        store.set_settings_section(section);
        ui.show()?;
        Ok(ui)
    }

    fn choose(ui: &Dashboard, x: f32, y: f32, key: Key) {
        ui.click_at(x, y);
        ui.press_key(key);
        ui.press_key(Key::Return);
    }

    fn pick_microphone(ui: &Dashboard, key: Key) {
        ui.set_recorder_menu_open(true);
        let menu = ui.get_video_overlay();
        choose(ui, menu.x + 230., menu.y + 229., key);
    }

    fn microphone_status(id: &str) -> Box<Status> {
        serde_json::from_value(serde_json::json!({
            "pid": 7, "settings": { "microphone": id }, "capture": {},
            "last_event": "", "library_revision": 0, "jobs": 0
        }))
        .unwrap()
    }

    fn microphone_dashboard(
        ui: &Dashboard,
        saved: &str,
        ids: &[&str],
    ) -> (mpsc::Receiver<Job>, impl Fn(Update)) {
        microphone_dashboard_with_capacity(ui, saved, ids, 2)
    }

    fn microphone_dashboard_with_capacity(
        ui: &Dashboard,
        saved: &str,
        ids: &[&str],
        capacity: usize,
    ) -> (mpsc::Receiver<Job>, impl Fn(Update)) {
        let (tx, jobs) = mpsc::sync_channel(capacity);
        let (updates, rx) = mpsc::channel();
        app::bind_dashboard(ui, None, tx, rx);
        let reply = move |update| {
            updates.send(update).unwrap();
            ui.invoke_dispatch();
        };
        reply(Update::Status(microphone_status(saved)));
        reply(microphone_sources(ids));
        (jobs, reply)
    }

    fn microphone_sources(ids: &[&str]) -> Update {
        Update::Sources(Sources {
            microphones: ids
                .iter()
                .map(|&id| Choice {
                    id: id.into(),
                    label: if id.is_empty() { "Off" } else { id }.into(),
                })
                .collect(),
            ..Default::default()
        })
    }

    fn quick_result(status: Option<Box<Status>>, result: Result<(), String>) -> Update {
        Update::MicrophoneResult {
            status,
            result,
            from_settings: false,
        }
    }

    #[test]
    fn quick_microphone_queues_reversals_before_confirmation() -> anyhow::Result<()> {
        let ui = dashboard(SettingsSection::Audio)?;
        let store = ui.global::<Store>();
        let (jobs, reply) = microphone_dashboard(&ui, "", &["", "default"]);
        let confirm = |id| reply(quick_result(Some(microphone_status(id)), Ok(())));

        for result in [Ok(()), Err("Rejected".into())] {
            pick_microphone(&ui, Key::Home);
            assert!(jobs.try_recv().is_err());
            pick_microphone(&ui, Key::End);
            pick_microphone(&ui, Key::Home);
            assert!(matches!(jobs.try_recv()?, Job::Microphone(id) if id == "default"));
            assert!(matches!(jobs.try_recv()?, Job::Microphone(id) if id.is_empty()));
            assert_eq!(store.get_active_microphone(), 0);
            assert_eq!(ui.get_mic_index(), 0);

            confirm("default");
            assert_eq!(store.get_active_microphone(), 1);
            pick_microphone(&ui, Key::Home);
            assert!(jobs.try_recv().is_err(), "Off is already queued");
            reply(quick_result(
                result.is_ok().then(|| microphone_status("")),
                result,
            ));
        }

        assert_eq!(ui.get_message(), "Rejected");
        assert_eq!(store.get_active_microphone(), 1);
        pick_microphone(&ui, Key::Home);
        assert!(matches!(jobs.try_recv()?, Job::Microphone(id) if id.is_empty()));
        confirm("");
        assert_eq!(store.get_active_microphone(), 0);
        assert_eq!(ui.get_mic_index(), 0);
        Ok(())
    }

    #[test]
    fn quick_microphone_respects_interleaved_audio_edits() -> anyhow::Result<()> {
        let ui = dashboard(SettingsSection::Audio)?;
        let store = ui.global::<Store>();
        let (jobs, reply) = microphone_dashboard(&ui, "default", &["", "default", "usb"]);

        pick_microphone(&ui, Key::Home);
        ui.set_recorder_menu_open(false);
        choose(&ui, 800., 250., Key::End);
        pick_microphone(&ui, Key::Home);
        assert!(matches!(jobs.try_recv()?, Job::Microphone(id) if id.is_empty()));
        assert!(matches!(jobs.try_recv()?, Job::Settings(edit)
            if edit.0.microphone == "default" && edit.1.microphone == "usb"));
        assert!(ui.get_message().contains("busy"));
        assert_eq!(store.get_requested_microphone(), 2);
        assert_eq!(store.get_pending_microphones(), 2);

        pick_microphone(&ui, Key::Home);
        assert!(matches!(jobs.try_recv()?, Job::Microphone(id) if id.is_empty()));
        assert_eq!(store.get_active_microphone(), 1);
        ui.set_quality_index(0);
        store.invoke_save_settings();
        assert!(matches!(jobs.try_recv()?, Job::Settings(edit)
            if edit.0.microphone == edit.1.microphone));
        assert_eq!(store.get_pending_microphones(), 3);
        assert_eq!(store.get_requested_microphone(), 0);

        reply(quick_result(Some(microphone_status("")), Ok(())));
        reply(Update::MicrophoneResult {
            status: Some(microphone_status("usb")),
            result: Ok(()),
            from_settings: true,
        });
        pick_microphone(&ui, Key::Home);
        assert!(jobs.try_recv().is_err(), "Off is already queued");
        reply(quick_result(Some(microphone_status("")), Ok(())));
        reply(Update::SettingsResult(Ok(())));
        assert_eq!(store.get_pending_microphones(), 0);
        assert_eq!(store.get_active_microphone(), 0);
        Ok(())
    }

    #[test]
    fn quick_microphone_can_retry_when_status_reports_rejection() -> anyhow::Result<()> {
        let ui = dashboard(SettingsSection::Audio)?;
        let (jobs, reply) = microphone_dashboard(&ui, "", &["", "usb"]);
        pick_microphone(&ui, Key::End);
        assert!(matches!(jobs.try_recv()?, Job::Microphone(id) if id == "usb"));
        let revision = ui.get_message_revision();
        let mut status = microphone_status("");
        status.last_event = "Rejected".into();
        status.library_revision += 1;
        reply(quick_result(Some(status), Err("Rejected".into())));
        // The library refresh has not returned yet.
        assert_eq!(ui.get_message(), "Rejected");
        assert_eq!(ui.get_message_revision(), revision + 1);
        pick_microphone(&ui, Key::End);
        assert!(matches!(jobs.try_recv(), Ok(Job::Microphone(id)) if id == "usb"));
        Ok(())
    }

    #[test]
    fn rejected_replay_edit_keeps_confirmed_microphone() -> anyhow::Result<()> {
        let ui = dashboard(SettingsSection::Audio)?;
        let store = ui.global::<Store>();
        let (jobs, reply) = microphone_dashboard_with_capacity(&ui, "", &["", "default"], 1);
        pick_microphone(&ui, Key::End);
        assert!(matches!(jobs.try_recv()?, Job::Microphone(id) if id == "default"));
        // Fill the queue with the start request. Stopping is allowed while
        // settings are pending, so the second edit reaches the busy queue.
        ui.invoke_toggle_buffer();
        reply(quick_result(Some(microphone_status("default")), Ok(())));
        assert_eq!(store.get_active_microphone(), 1);
        ui.invoke_toggle_buffer();
        assert!(ui.get_message().contains("busy"));
        assert!(matches!(jobs.try_recv()?, Job::Settings(edit)
            if edit.1.replay_enabled && edit.0.microphone == edit.1.microphone));
        assert_eq!(store.get_active_microphone(), 1);
        pick_microphone(&ui, Key::Home);
        assert!(matches!(jobs.try_recv()?, Job::Microphone(id) if id.is_empty()));
        Ok(())
    }

    #[test]
    fn frame_rate_edits_keep_the_microphone_off_across_refresh() -> anyhow::Result<()> {
        let ui = dashboard(SettingsSection::Quality)?;
        let store = ui.global::<Store>();
        let (jobs, reply) =
            microphone_dashboard_with_capacity(&ui, "", &["", "default", "usb"], 16);
        let confirm = |expected: &str| -> anyhow::Result<Box<Status>> {
            let Job::Microphone(id) = jobs.try_recv()? else {
                anyhow::bail!("Expected a quick microphone change")
            };
            assert_eq!(id, expected);
            let status = microphone_status(&id);
            reply(quick_result(Some(status.clone()), Ok(())));
            Ok(status)
        };

        // Opening the menu refreshes devices. USB disappears before its selection settles.
        ui.global::<Store>().invoke_refresh_sources();
        pick_microphone(&ui, Key::End);
        assert!(matches!(jobs.try_recv()?, Job::Sources));
        reply(microphone_sources(&["", "default"]));
        confirm("usb")?;
        assert_eq!(
            (store.get_active_microphone(), ui.get_mic_index()),
            (-1, -1)
        );

        pick_microphone(&ui, Key::End);
        ui.set_recorder_menu_open(false);
        ui.global::<Store>().invoke_refresh_sources();
        pick_microphone(&ui, Key::Home);
        ui.set_recorder_menu_open(false);
        choose(&ui, 800., 250., Key::Home);

        confirm("default")?;
        assert!(matches!(jobs.try_recv()?, Job::Sources));
        reply(microphone_sources(&["", "default"]));
        let mut current = confirm("")?;
        assert_eq!(store.get_active_microphone(), 0);
        // Change frame rate again before the first settings reply arrives.
        choose(&ui, 800., 250., Key::End);

        for fps in [24, 120] {
            let Job::Settings(edit) = jobs.try_recv()? else {
                anyhow::bail!("Expected a frame rate edit")
            };
            let (before, after) = *edit;
            let microphone = after.microphone.clone();
            settings::apply_edit(&mut current.settings, &before, after)?;
            assert_eq!(current.settings.fps, fps);
            assert_eq!(
                (
                    before.microphone.as_str(),
                    microphone.as_str(),
                    current.settings.microphone.as_str()
                ),
                ("usb", "usb", ""),
                "{fps} FPS edit"
            );
            reply(Update::Status(current.clone()));
            reply(Update::SettingsResult(Ok(())));
        }
        assert_eq!((store.get_active_microphone(), ui.get_mic_index()), (0, 0));
        assert_eq!(store.get_pending_microphones(), 0);
        assert!(jobs.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn missing_microphone_after_two_replay_rollbacks() -> anyhow::Result<()> {
        missing_microphone_rollback(2)
    }

    #[test]
    fn missing_microphone_after_one_replay_rollback() -> anyhow::Result<()> {
        missing_microphone_rollback(1)
    }

    #[test]
    fn missing_microphone_after_full_queue() -> anyhow::Result<()> {
        missing_microphone_rollback(0)
    }

    fn missing_microphone_rollback(rejections: usize) -> anyhow::Result<()> {
        let ui = dashboard(SettingsSection::Audio)?;
        let store = ui.global::<Store>();
        let (jobs, reply) = microphone_dashboard(&ui, "", &["", "default", "usb"]);
        ui.global::<Store>().invoke_refresh_sources();
        pick_microphone(&ui, Key::End);
        assert!(matches!(jobs.try_recv()?, Job::Sources));
        assert!(matches!(jobs.try_recv()?, Job::Microphone(id) if id == "usb"));
        // The device disappears before its preference is saved with Replay off.
        reply(microphone_sources(&["", "default"]));
        reply(quick_result(Some(microphone_status("usb")), Ok(())));

        for _ in 0..rejections {
            ui.invoke_toggle_buffer();
            assert!(matches!(jobs.try_recv()?, Job::Settings(edit)
                if !edit.0.replay_enabled && edit.1.replay_enabled && edit.1.microphone == "usb"));
            reply(Update::SettingsResult(Err("Microphone unavailable".into())));
        }
        if rejections == 0 {
            ui.global::<Store>().invoke_refresh_sources();
            ui.global::<Store>().invoke_refresh_sources();
            ui.invoke_toggle_buffer();
            assert!(ui.get_message().contains("busy"));
            assert!(matches!(jobs.try_recv()?, Job::Sources));
            assert!(matches!(jobs.try_recv()?, Job::Sources));
        }
        assert_eq!(store.get_active_microphone(), 2);
        assert_eq!(ui.get_mic_index(), 2);
        pick_microphone(&ui, Key::Home);
        assert!(matches!(jobs.try_recv()?, Job::Microphone(id) if id.is_empty()));
        reply(quick_result(Some(microphone_status("")), Ok(())));
        assert_eq!(store.get_active_microphone(), 0);
        assert_eq!(ui.get_mic_index(), 0);
        ui.set_quality_index(0);
        store.invoke_save_settings();
        let Job::Settings(edit) = jobs.try_recv()? else {
            anyhow::bail!("Expected a quality edit")
        };
        assert_ne!(edit.0.bitrate_kbps, edit.1.bitrate_kbps);
        assert!(edit.0.microphone.is_empty() && edit.1.microphone.is_empty());
        Ok(())
    }

    #[test]
    fn missing_microphone_in_status_and_source_refresh() -> anyhow::Result<()> {
        let ui = dashboard(SettingsSection::Audio)?;
        let store = ui.global::<Store>();
        let (_jobs, reply) = microphone_dashboard(&ui, "", &["", "default"]);
        let mut status = microphone_status("usb");
        status.settings.fps = 30;
        reply(Update::Status(status));
        assert_eq!((store.get_active_microphone(), ui.get_mic_index()), (2, 2));
        reply(microphone_sources(&["", "default"]));
        assert_eq!((store.get_active_microphone(), ui.get_mic_index()), (2, 2));
        // A shortcut update and a quick change must leave a deliberate Audio edit alone.
        ui.set_mic_index(1);
        let mut off = microphone_status("");
        off.settings.fps = 30;
        off.settings.save_hotkey = "F6".into();
        reply(Update::Status(off));
        assert_eq!(ui.get_saved_shortcuts().replay, "F6");
        assert_eq!((store.get_active_microphone(), ui.get_mic_index()), (0, 1));
        Ok(())
    }

    #[test]
    fn quick_microphone_can_reverse_after_lost_status() -> anyhow::Result<()> {
        let ui = dashboard(SettingsSection::Audio)?;
        let (jobs, reply) = microphone_dashboard(&ui, "", &["", "default"]);
        pick_microphone(&ui, Key::End);
        assert!(matches!(jobs.try_recv()?, Job::Microphone(id) if id == "default"));
        reply(Update::Offline("Status failed".into()));
        reply(quick_result(None, Ok(())));
        assert!(!ui.get_connected() && ui.get_recorder_menu_open());
        assert_eq!(ui.global::<Store>().get_active_microphone(), 0);
        ui.press_key(Key::UpArrow);
        assert!(
            jobs.try_recv().is_err(),
            "Clamping at Off is not a selection"
        );
        pick_microphone(&ui, Key::Home);
        assert!(matches!(jobs.try_recv(), Ok(Job::Microphone(id)) if id.is_empty()));
        reply(quick_result(Some(microphone_status("")), Ok(())));
        assert!(ui.get_connected());
        pick_microphone(&ui, Key::Home);
        assert!(jobs.try_recv().is_err(), "Off is now confirmed");
        Ok(())
    }

    #[test]
    fn quick_microphone_follows_changes_from_audio_settings() -> anyhow::Result<()> {
        let ui = dashboard(SettingsSection::Audio)?;
        let store = ui.global::<Store>();
        let (tx, requests) = mpsc::channel();
        store.on_quick_microphone(move |index| tx.send(index).unwrap());
        pick_microphone(&ui, Key::End);
        assert_eq!(requests.try_recv(), Ok(1));
        assert_eq!(store.get_active_microphone(), 0);

        // Confirm the request, then turn the microphone off from Audio while the menu is hidden.
        ui.set_recorder_menu_open(false);
        ui.set_mic_index(1);
        store.set_active_microphone(1);
        choose(&ui, 800., 250., Key::Home);
        assert_eq!(ui.get_mic_index(), 0);
        store.set_active_microphone(ui.get_mic_index());
        assert!(requests.try_recv().is_err());
        pick_microphone(&ui, Key::End);
        assert_eq!(requests.try_recv(), Ok(1));
        Ok(())
    }

    #[test]
    fn portal_mode_can_be_reselected_after_rollback() -> anyhow::Result<()> {
        let ui = dashboard(SettingsSection::Capture)?;
        let store = ui.global::<Store>();
        let mut sources = Sources {
            targets: ["display:0", "portal:window"]
                .map(|id| Choice {
                    id: id.into(),
                    label: id.into(),
                })
                .into(),
            ..Default::default()
        };
        let saved = Settings::default();
        settings::populate(&ui, &saved, &mut sources);
        assert!(store.get_portal_capture());
        let weak = ui.as_weak();
        let choices = sources.clone();
        store.on_select_mode(move |mode| settings::source_mode(&weak.unwrap(), &choices, mode));
        let weak = ui.as_weak();
        let (tx, requests) = mpsc::channel();
        store.on_save_settings(move || tx.send(weak.unwrap().get_target_index()).unwrap());
        for attempt in 1..=2 {
            choose(&ui, 800., 196., Key::End);
            assert_eq!(requests.try_recv(), Ok(1), "Window selection {attempt}");
            assert_eq!(store.get_source_mode(), 2);
            assert!(!ui.get_source_is_window());
            // A rejected save restores the current recorder settings.
            settings::populate(&ui, &saved, &mut sources);
            assert_eq!(ui.get_target_index(), 0);
            assert_eq!(store.get_source_mode(), 0);
        }
        Ok(())
    }

    #[test]
    fn offline_return_keeps_the_custom_game_prompt_for_retry() -> anyhow::Result<()> {
        let ui = dashboard(SettingsSection::Capture)?;
        let (tx, requests) = mpsc::channel();
        ui.on_register_game(move |path, name| tx.send((path, name)).unwrap());
        ui.invoke_name_custom_game("game.exe".into(), "".into());
        ui.press_key(Key::Return);
        assert!(requests.try_recv().is_err());
        ui.press_key("Sample");
        ui.set_connected(false);
        ui.press_key(Key::Return);
        assert!(requests.try_recv().is_err());
        ui.set_connected(true);
        ui.press_key(Key::Return);
        assert_eq!(requests.try_recv()?, ("game.exe".into(), "Sample".into()));
        Ok(())
    }

    #[test]
    fn pending_login_item_keeps_the_sign_in_switch_cancellable() {
        use serde_json::json;
        let mut capture = json!({});
        assert_eq!(login_item_checked(&capture), None);
        capture["start_at_login"] = false.into();
        assert_eq!(login_item_checked(&capture), Some(false));
        capture["start_at_login_pending"] = true.into();
        assert_eq!(login_item_checked(&capture), Some(true));
        capture["start_at_login_pending"] = false.into();
        assert_eq!(login_item_checked(&capture), Some(false));
        capture["start_at_login"] = true.into();
        assert_eq!(login_item_checked(&capture), Some(true));
    }

    #[test]
    fn resolved_login_item_dismisses_only_its_approval_notice() -> anyhow::Result<()> {
        use clipp_protocol::MACOS_LOGIN_APPROVAL_NOTICE;
        use serde_json::json;

        let ui = crate::test_dashboard()?;
        let app = crate::app::bind_dashboard(&ui, None, mpsc::sync_channel(4).0, mpsc::channel().1);
        let mut status: Status = serde_json::from_value(json!({
            "pid": 1, "settings": Settings::default(), "jobs": 0, "library_revision": 0,
            "capture": {"start_at_login": false, "start_at_login_pending": false},
            "last_event": MACOS_LOGIN_APPROVAL_NOTICE,
        }))?;
        let refresh = |status: &Status| app.borrow_mut().update_status(&ui, status.clone(), None);
        // A fresh dashboard can reconnect to a recorder retaining the pre-cancel event.
        refresh(&status);
        assert_eq!(ui.get_message(), "");
        ui.set_message("Capture failed".into());
        refresh(&status);
        assert_eq!(ui.get_message(), "Capture failed");

        status.capture["start_at_login_pending"] = true.into();
        refresh(&status);
        assert_eq!(ui.get_message(), MACOS_LOGIN_APPROVAL_NOTICE);

        status.last_event.clear();
        status.capture["start_at_login_pending"] = false.into();
        refresh(&status);
        assert_eq!(ui.get_message(), "");
        ui.set_message(MACOS_LOGIN_APPROVAL_NOTICE.into());
        status.capture["start_at_login"] = true.into();
        refresh(&status);
        assert_eq!(ui.get_message(), "");

        status.last_event = "Capture failed".into();
        refresh(&status);
        assert_eq!(ui.get_message(), "Capture failed");
        Ok(())
    }

    #[test]
    fn only_explicit_capture_refresh_can_request_screen_access() -> anyhow::Result<()> {
        let ui = crate::test_dashboard()?;
        let (tx, jobs) = mpsc::sync_channel(8);
        let state = app::bind_dashboard(&ui, None, tx, mpsc::channel().1);
        let store = ui.global::<Store>();
        ui.set_connected(true);
        store.invoke_refresh_capture_sources();
        assert!(jobs.try_recv().is_err());
        store.set_page(AppPage::Settings);
        store.set_settings_section(SettingsSection::Audio);
        store.invoke_refresh_capture_sources();
        assert!(jobs.try_recv().is_err());
        store.invoke_refresh_sources();
        assert!(matches!(jobs.try_recv()?, Job::Sources));
        store.set_settings_section(SettingsSection::Capture);
        state.borrow_mut().sources_checked = None;
        state.borrow_mut().refresh_sources(&ui, false);
        assert!(matches!(jobs.try_recv()?, Job::Sources));
        // The titlebar quick menu is silent even on the Capture page.
        store.invoke_refresh_sources();
        assert!(matches!(jobs.try_recv()?, Job::Sources));
        store.invoke_refresh_capture_sources();
        assert!(matches!(jobs.try_recv()?, Job::RefreshCaptureSources));
        Ok(())
    }

    #[test]
    fn an_empty_window_picker_disarms_replay_until_a_window_is_confirmed() -> anyhow::Result<()> {
        use clipp_protocol::Command;
        use slint::Model;

        let ui = crate::test_dashboard()?;
        let (tx, jobs) = mpsc::sync_channel(8);
        let state = app::bind_dashboard(&ui, None, tx, mpsc::channel().1);
        let store = ui.global::<Store>();
        ui.set_connected(true);
        store.set_supports_games(true);
        let desktop = Settings {
            target: "display:0".into(),
            replay_enabled: true,
            ..Default::default()
        };
        {
            let mut app = state.borrow_mut();
            app.settings = Some(desktop.clone());
            app.settings_choices = settings::populate(&ui, &desktop, &mut app.sources);
        }
        store.invoke_select_mode(1);
        assert!(settings::confirmed_target(
            &ui,
            &state.borrow().sources,
            clipp_protocol::AUTO_GAME
        ));
        store.invoke_select_mode(2);
        assert!(ui.get_target_index() >= 0);
        store.invoke_save_settings();
        let Job::Settings(unbind) = jobs.try_recv()? else {
            anyhow::bail!("Expected a disarmed window selection")
        };
        assert_eq!(unbind.1.target, "window:0");
        assert!(!unbind.1.replay_enabled);
        let blocked = || {
            ui.invoke_toggle_buffer();
            ui.invoke_toggle_session();
            ui.invoke_take_screenshot();
            assert!(jobs.try_recv().is_err());
        };
        blocked();
        let available = Sources {
            targets: vec![Choice {
                id: "window:27".into(),
                label: "Example".into(),
            }],
            ..Default::default()
        };
        // A permission response may arrive before the save result.
        state.borrow_mut().update_sources(&ui, available);
        assert_eq!(
            store
                .get_mode_targets()
                .row_data(store.get_mode_index() as usize)
                .unwrap(),
            "Choose a window"
        );
        {
            let mut app = state.borrow_mut();
            app.settings = Some(unbind.1);
            app.settings_result(&ui, Ok(()));
        }
        blocked();
        store.set_mode_index(0);
        ui.set_target_index(0);
        store.invoke_save_settings();
        let Job::Settings(bind) = jobs.try_recv()? else {
            anyhow::bail!("Expected an explicit window selection")
        };
        assert_eq!(bind.1.target, "window:27");
        blocked();
        {
            let mut app = state.borrow_mut();
            app.settings = Some(bind.1);
            app.settings_result(&ui, Ok(()));
        }
        ui.invoke_take_screenshot();
        assert!(
            matches!(jobs.try_recv()?, Job::Request(Command::Screenshot { expected_target: Some(target) }) if target == "window:27")
        );
        ui.invoke_toggle_session();
        assert!(
            matches!(jobs.try_recv()?, Job::Request(Command::StartSession { expected_target: Some(target) }) if target == "window:27")
        );
        ui.set_session_active(true);
        store.invoke_select_mode(0);
        ui.invoke_toggle_session();
        assert!(matches!(
            jobs.try_recv()?,
            Job::Request(Command::StopSession)
        ));
        Ok(())
    }

    #[test]
    fn storage_readings_distinguish_missing_from_zero() {
        assert_eq!(storage_size(None, "used"), "");
        assert_eq!(storage_size(Some(0), "free"), "0 B free");
        assert_eq!(storage_fraction(None, Some(40)), None);
        assert_eq!(storage_fraction(Some(10), None), None);
        assert_eq!(storage_fraction(Some(0), Some(0)), None);
    }

    #[test]
    fn storage_meter_spans_empty_to_full_without_integer_overflow() {
        assert_eq!(storage_fraction(Some(0), Some(10)), Some(0.0));
        assert_eq!(storage_fraction(Some(2), Some(6)), Some(0.25));
        assert_eq!(storage_fraction(Some(u64::MAX), Some(u64::MAX)), Some(0.5));
        assert_eq!(storage_fraction(Some(10), Some(0)), Some(1.0));
    }

    #[test]
    fn dashboard_acceleration_is_optional_and_rolls_back_on_save_failure() -> anyhow::Result<()> {
        let ui = crate::test_dashboard()?;
        let (tx, jobs) = mpsc::sync_channel(4);
        let app = app::bind_dashboard(&ui, None, tx, mpsc::channel().1);
        let store = ui.global::<Store>();
        ui.window().set_size(slint::LogicalSize::new(1170., 900.));
        ui.set_connected(true);
        store.set_page(AppPage::Settings);
        store.set_settings_section(SettingsSection::Alerts);
        store.set_has_presets(true);
        let mut base = Settings {
            theme: Some(AppTheme::Default),
            preferences: Some(Default::default()),
            start_clips_muted: Some(false),
            recording_options: Some(Default::default()),
            discord_presence: Some(true),
            discord_game: Some(true),
            ..Default::default()
        };
        app.borrow_mut().settings = Some(base.clone());
        app.borrow().sync_pending_settings(&ui);
        assert!(!store.get_has_hardware_acceleration());
        store.invoke_toggle_hardware_acceleration();
        assert!(jobs.try_recv().is_err());

        base.dashboard_hardware_acceleration = Some(false);
        app.borrow_mut().settings = Some(base.clone());
        app.borrow().sync_pending_settings(&ui);
        settings::populate(&ui, &base, &mut app.borrow_mut().sources);
        assert!(store.get_has_hardware_acceleration());
        assert!(!store.get_hardware_acceleration());
        ui.show()?;
        if let Some(path) = std::env::var_os("CLIPP_TEST_GENERAL_PNG") {
            let image = ui.window().take_snapshot()?;
            crate::save_snapshot(path, &image)?;
        }
        ui.click_at(976., 346.);
        assert!(store.get_hardware_acceleration());
        let Job::Settings(edit) = jobs.try_recv()? else {
            anyhow::bail!("Expected dashboard edit")
        };
        assert_eq!(edit.0, base);
        let mut current = base.clone();
        current.replay_enabled = !base.replay_enabled;
        settings::apply_edit(&mut current, &edit.0, edit.1)?;
        assert_ne!(current.replay_enabled, base.replay_enabled);
        assert_eq!(current.dashboard_hardware_acceleration, Some(true));
        app.borrow_mut()
            .settings_result(&ui, Err("Write failed".into()));
        assert!(!store.get_hardware_acceleration());
        Ok(())
    }

    #[test]
    fn theme_picker_keeps_the_latest_edit_and_rolls_back_a_failed_save() -> anyhow::Result<()> {
        let ui = crate::test_dashboard()?;
        let (tx, jobs) = mpsc::sync_channel(4);
        let app = app::bind_dashboard(&ui, None, tx, mpsc::channel().1);
        let store = ui.global::<Store>();
        let theme = ui.global::<Theme>();
        ui.window().set_size(slint::LogicalSize::new(1170., 760.));
        ui.set_connected(true);
        store.set_page(AppPage::Settings);
        store.set_settings_section(SettingsSection::Alerts);
        let base = Settings {
            theme: Some(AppTheme::Default),
            playback_volume: Some(33),
            ..Default::default()
        };
        app.borrow_mut().settings = Some(base.clone());
        app.borrow().sync_pending_settings(&ui);
        ui.show()?;
        ui.click_at(432., 192.);
        assert_eq!(theme.get_canvas(), slint::Color::from_rgb_u8(29, 26, 24));
        ui.press_key(Key::Tab);
        ui.press_key(Key::Return);
        assert_eq!(theme.get_canvas(), slint::Color::from_rgb_u8(0, 0, 0));
        assert_eq!(theme.get_player(), theme.get_canvas());
        assert_eq!(theme.get_player_controls(), theme.get_canvas());
        assert_eq!(theme.get_trim(), theme.get_muted());
        theme.set_system_background(slint::Color::from_rgb_u8(255, 255, 255));
        theme.set_high_contrast(true);
        assert_eq!(theme.get_canvas(), slint::Color::from_rgb_u8(255, 255, 255));
        assert_eq!(theme.get_player(), theme.get_system_background());
        assert_eq!(theme.get_player_controls(), theme.get_system_background());
        assert_eq!(theme.get_trim(), theme.get_text());
        theme.set_high_contrast(false);
        assert_eq!(theme.get_canvas(), slint::Color::from_rgb_u8(0, 0, 0));

        for expected in [AppTheme::OhneB, AppTheme::Oled] {
            let Job::Settings(edit) = jobs.try_recv()? else {
                anyhow::bail!("Expected a settings edit")
            };
            let mut current = base.clone();
            current.playback_volume = Some(75);
            settings::apply_edit(&mut current, &edit.0, edit.1)?;
            assert_eq!(current.theme, Some(expected));
            assert_eq!(current.playback_volume, Some(75));
        }
        let mut app = app.borrow_mut();
        app.settings.as_mut().unwrap().theme = Some(AppTheme::OhneB);
        app.settings_result(&ui, Ok(()));
        assert_eq!(theme.get_selected(), 2);
        app.settings_result(&ui, Err("Write failed".into()));
        assert_eq!(theme.get_selected(), 1);
        assert_eq!(ui.get_message(), "Write failed");
        Ok(())
    }

    #[test]
    fn trash_retention_settings() -> anyhow::Result<()> {
        let ui = crate::test_dashboard()?;
        let (tx, jobs) = mpsc::sync_channel(4);
        let state = app::bind_dashboard(&ui, None, tx, mpsc::channel().1);
        let store = ui.global::<Store>();
        ui.window().set_size(slint::LogicalSize::new(1170., 800.));
        ui.set_connected(true);
        ui.set_capture_source("Display 1".into());
        store.set_page(AppPage::Settings);
        store.set_settings_section(SettingsSection::Storage);
        store.set_has_presets(true);
        store.set_library_path("Example library".into());
        let base = Settings {
            preferences: Some(Default::default()),
            trash_retention_days: Some(30),
            ..Default::default()
        };
        state.borrow_mut().settings = Some(base.clone());
        settings::populate(&ui, &base, &mut state.borrow_mut().sources);
        ui.show()?;
        if let Some(path) = std::env::var_os("CLIPP_TEST_STORAGE_PNG") {
            let image = ui.window().take_snapshot()?;
            crate::save_snapshot(path, &image)?;
        }
        assert_eq!(store.get_retention_index(), 3);
        for (index, days) in [0, 7, 14, 30].into_iter().enumerate() {
            store.set_retention_index(index as i32);
            store.invoke_save_settings();
            let Job::Settings(edit) = jobs.try_recv()? else {
                anyhow::bail!("Expected a retention edit")
            };
            let mut current = base.clone();
            current.replay_enabled = true;
            settings::apply_edit(&mut current, &edit.0, edit.1)?;
            assert!(current.replay_enabled);
            assert_eq!(current.trash_retention_days, Some(days));
        }
        let mut legacy = base;
        legacy.trash_retention_days = None;
        settings::populate(&ui, &legacy, &mut state.borrow_mut().sources);
        assert_eq!(store.get_retention_index(), -1);
        Ok(())
    }

    #[test]
    fn replay_custom_seconds_and_presets_use_the_shortcut_editor() -> anyhow::Result<()> {
        let ui = dashboard(SettingsSection::Shortcuts)?;
        let (tx, jobs) = mpsc::sync_channel(2);
        let state = app::bind_dashboard(&ui, None, tx, mpsc::channel().1);
        let mut current = microphone_status("");
        current.settings.preferences = Some(Default::default());
        current.settings.replay_options = Some(Default::default());
        current.settings.encoding = Some(Default::default());
        current.settings.recording_options = Some(Default::default());
        state.borrow_mut().update_status(&ui, *current, None);
        slint::platform::update_timers_and_animations();
        ui.window().take_snapshot()?;
        choose(&ui, 741., 235., Key::End);
        for digit in ["6", "0", "1"] {
            ui.press_key(digit);
        }
        ui.press_key(Key::Return);
        assert!(jobs.try_recv().is_err());
        ui.press_key(Key::Backspace);
        ui.press_key("0");
        ui.press_key(Key::Return);
        let Job::SaveShortcuts(draft) = jobs.try_recv().expect("custom submission") else {
            panic!("Missing custom duration")
        };
        assert_eq!(draft.replay_seconds, 600);
        ui.set_shortcuts_pending(false);
        choose(&ui, 741., 403., Key::Home);
        let Job::SaveShortcuts(draft) = jobs.try_recv().expect("preset submission") else {
            panic!("Missing preset")
        };
        assert_eq!(draft.fourth_seconds, 15);
        assert_eq!(draft.replay_seconds, 600);

        ui.set_shortcuts_pending(false);
        let store = ui.global::<Store>();
        store.set_settings_section(SettingsSection::Quality);
        slint::platform::update_timers_and_animations();
        ui.window().take_snapshot()?;
        choose(&ui, 741., 520., Key::End);
        ui.press_key("9");
        ui.press_key("3");
        ui.press_key(Key::Return);
        let Job::Settings(edit) = jobs.try_recv().expect("custom buffer") else {
            panic!("Missing buffer edit")
        };
        assert_eq!(
            edit.1.replay_options.as_ref().unwrap().buffer_seconds,
            Some(93)
        );
        assert_eq!(edit.1.replay_seconds, 30);
        choose(&ui, 741., 520., Key::Home);
        let Job::Settings(edit) = jobs.try_recv().expect("automatic buffer") else {
            panic!("Missing automatic buffer edit")
        };
        assert_eq!(edit.1.replay_options.as_ref().unwrap().buffer_seconds, None);
        Ok(())
    }
}
