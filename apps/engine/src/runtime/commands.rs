use super::Engine;
use crate::{storage::settings::store_settings, tray, work::MediaJob};
use anyhow::{Context, Result, ensure};
use clipp_protocol::{Command, EditOutput, GameMode, Settings, Status};
use serde_json::{Value, json};
use std::path::Path;

fn local_path(path: &Path) -> Result<()> {
    ensure!(
        clipp_protocol::local_path(path),
        "Choose a file on a local drive"
    );
    Ok(())
}

fn preset_status(capture: &mut Value, settings: &Settings, executable: Option<&Path>) {
    let preset = settings.preset_for(executable);
    let mode = preset.map_or(GameMode::Clips, |p| p.mode);
    let height = preset
        .and_then(|p| p.resolution)
        .map_or(settings.height, |[_, height]| height);
    let fps = preset.and_then(|p| p.fps).unwrap_or(settings.fps);
    let seconds = preset
        .and_then(|p| p.replay_seconds)
        .unwrap_or(settings.replay_seconds);
    capture["preset_mode"] = json!(mode);
    capture["effective_replay_seconds"] = json!(seconds);
    capture["effective_quality"] = json!(format!("{height}p · {fps} FPS"));
    if let Some(p) = preset {
        capture["active_preset"] = json!(p.name);
        capture["preset_microphone"] = json!(p.microphone);
        capture["preset_system_audio"] = json!(p.desktop_audio);
    }
}

impl Engine {
    fn status(&mut self) -> Status {
        let mut settings = self.settings.clone();
        // The v1 dashboard rejects unknown fields inside settings but accepts new status fields.
        let options = settings.recording_options.take().unwrap_or_default();
        let encoding = settings.encoding.take().unwrap_or_default();
        let screenshot_hotkey = settings.screenshot_hotkey.take();
        let preview_hotkey = Some(settings.preview_hotkey.take().unwrap_or_default());
        let mut capture = self
            .capture
            .status_for_target(&self.settings.target, self.selected_window.as_deref());
        capture["available_bytes"] = crate::capture::available_space(&self.library_root)
            .ok()
            .into();
        capture["storage_disconnected"] = self
            .settings
            .preferences
            .as_ref()
            .and_then(|p| p.library_folder.as_deref())
            .is_some_and(|p| !p.is_dir())
            .into();
        #[cfg(target_os = "linux")]
        {
            capture["remembered_display"] = crate::capture::display::remembered(&self.root).into();
            if let Some(enabled) = tray::autostart::enabled() {
                capture["start_at_login"] = enabled.into();
            }
        }
        #[cfg(target_os = "macos")]
        tray::autostart::report(&mut capture, &mut self.last);
        capture["library_folder"] = json!(self.library_root);
        capture["max_filter_games"] = json!(clipp_protocol::MAX_FILTER_GAMES);
        capture["library_bytes"] = json!(
            self.media
                .used_bytes
                .load(std::sync::atomic::Ordering::Acquire)
        );
        let executable = self
            .selected_window
            .as_deref()
            .filter(|w| w.alive())
            .and_then(|w| w.executable.as_deref());
        preset_status(&mut capture, &settings, executable);
        Status {
            game_presets: Some(std::mem::take(&mut settings.game_presets)),
            preferences: Some(settings.preferences.take().unwrap_or_default()),
            replay_options: Some(settings.replay_options.take().unwrap_or_default()),
            pid: std::process::id(),
            discord_game: Some(settings.discord_game.take().unwrap_or(true)),
            discord_presence: Some(settings.discord_presence.take().unwrap_or(true)),
            start_clips_muted: Some(settings.start_clips_muted.take().unwrap_or(false)),
            playback_volume: Some(settings.playback_volume.take().unwrap_or(100)),
            theme: Some(settings.theme.take().unwrap_or_default()),
            dashboard_hardware_acceleration: Some(
                settings
                    .dashboard_hardware_acceleration
                    .take()
                    .unwrap_or(false),
            ),
            trash_retention_days: Some(settings.trash_retention_days.take().unwrap_or(30)),
            settings,
            recording_options: Some(options),
            encoding: Some(encoding),
            capture,
            jobs: self.media.pending_jobs(),
            render: Some(self.media.render_status()),
            library_revision: self.media.revision(),
            last_event: self.last.clone(),
            update: self.updates.status(),
            screenshot_hotkey,
            preview_hotkey,
        }
    }
    fn configure(&mut self, mut next: Settings) -> Result<()> {
        next.discord_game = next
            .discord_game
            .or(self.settings.discord_game)
            .filter(|enabled| !enabled);
        next.discord_presence = next
            .discord_presence
            .or(self.settings.discord_presence)
            .filter(|enabled| !enabled);
        next.start_clips_muted = next
            .start_clips_muted
            .or(self.settings.start_clips_muted)
            .filter(|enabled| *enabled);
        next.playback_volume = next
            .playback_volume
            .or(self.settings.playback_volume)
            .filter(|&volume| volume != 100);
        next.dashboard_hardware_acceleration = next
            .dashboard_hardware_acceleration
            .or(self.settings.dashboard_hardware_acceleration)
            .filter(|enabled| *enabled);
        next.trash_retention_days = next
            .trash_retention_days
            .or(self.settings.trash_retention_days)
            .filter(|&days| days != 30);
        next.theme = next
            .theme
            .or(self.settings.theme)
            .filter(|theme| *theme != Default::default());
        next.encoding = next
            .encoding
            .or(self.settings.encoding)
            .filter(|e| *e != Default::default());
        next.preferences = next
            .preferences
            .or_else(|| self.settings.preferences.clone())
            .filter(|p| *p != Default::default());
        next.replay_options = next
            .replay_options
            .or_else(|| self.settings.replay_options.clone())
            .filter(|r| *r != Default::default());
        next.recording_options = next
            .recording_options
            .or(self.settings.recording_options)
            .filter(|options| *options != Default::default());
        next.screenshot_hotkey = next
            .screenshot_hotkey
            .or_else(|| self.settings.screenshot_hotkey.clone());
        next.preview_hotkey = next
            .preview_hotkey
            .or_else(|| self.settings.preview_hotkey.clone())
            .filter(|key| !key.is_empty());
        next.validate()?;
        // Match the picker's decimal spelling before comparing sources or saving settings.
        #[cfg(unix)]
        if let Some(ticket) = next.target.strip_prefix("window:")
            && ticket.starts_with(['+', '0'])
        {
            next.target = format!("window:{}", ticket.parse::<u64>()?);
        }
        // A dashboard-only change must leave active capture and registered hotkeys alone.
        if next.theme != self.settings.theme
            || next.dashboard_hardware_acceleration != self.settings.dashboard_hardware_acceleration
        {
            let mut dashboard = self.settings.clone();
            dashboard.theme = next.theme;
            dashboard.dashboard_hardware_acceleration = next.dashboard_hardware_acceleration;
            if next == dashboard {
                store_settings(&self.root, &next)?;
                self.settings = next;
                return Ok(());
            }
        }
        tray::bindings(&next)?;
        #[cfg(windows)]
        if let Some(window) = &self.selected_window {
            window.normalize(&mut next.target);
        }
        let exe = self
            .selected_window
            .as_ref()
            .and_then(|w| w.executable.as_deref());
        if let Some(change) = super::capture_settings::source_switch(
            &self.settings,
            &next,
            exe,
            crate::capture::replay_policy().retain_input_selection,
        ) {
            ensure!(
                !self.capture.state().recording,
                "Stop the current session before changing capture settings"
            );
            // Opening the new input may fail or wait on a permission dialog.
            // Neither rollback nor a recorder restart may resume the old source.
            self.settings.replay_enabled = false;
            let stopped = self.capture.stop_input();
            self.collect();
            if change.retain_audio && self.settings.game_presets != next.game_presets {
                self.capture.set_presets(&next.game_presets);
                self.game_finder = Default::default();
            }
            if change.retire_target {
                self.selected_window = None;
                self.game_finder = Default::default();
            }
            change.retain_selection(&mut self.settings, &next);
            store_settings(&self.root, &self.settings)
                .context("Replay stopped, but could not save the change")?;
            stopped?;
            return self
                .apply_capture_settings(next)
                .context(if change.retain_audio {
                    "Replay paused. Audio choices saved, but capture could not switch sources"
                } else {
                    "Replay paused. Could not switch capture sources"
                });
        }
        self.apply_capture_settings(next)
    }

    fn apply_capture_settings(&mut self, mut next: Settings) -> Result<()> {
        let keep_auto =
            next.target == clipp_protocol::AUTO_GAME && next.target == self.settings.target;
        let selected_window = if keep_auto {
            self.selected_window.clone().filter(|w| w.alive())
        } else {
            crate::capture::Binding::prepare(
                &mut next.target,
                self.selected_window.as_ref(),
                &self.tray.windows,
            )?
        };
        let (old_capture, old_mode) =
            super::effective(&self.settings, self.selected_window.as_deref());
        let (next_capture, next_mode) = super::effective(&next, selected_window.as_deref());
        let state = self.capture.state();
        let restart = old_mode != next_mode
            || !super::capture_settings::same_stream(&old_capture, &next_capture)
            || (next.replay_enabled && !state.active && next == self.settings);
        ensure!(
            !restart || !state.recording,
            "Stop the current session before changing capture settings"
        );
        #[cfg(windows)]
        let shortcuts = self.tray.edit(&next)?;
        #[cfg(not(windows))]
        self.tray.bind(&next)?;
        let apply = (|| -> Result<()> {
            let arm = restart
                && next.replay_enabled
                && next_mode != clipp_protocol::GameMode::Off
                && (next.target != clipp_protocol::AUTO_GAME || selected_window.is_some());
            if restart {
                if state.active {
                    self.capture.stop_input()?;
                    self.collect();
                }
                // Automatic selection can be armed before a window exists.
                // Request access on this explicit action, never on a scan.
                #[cfg(target_os = "macos")]
                if next.replay_enabled && next.target == clipp_protocol::AUTO_GAME && !arm {
                    crate::capture::Selector::request_access()?;
                }
                if arm {
                    self.capture
                        .start(&next_capture, selected_window.as_deref())?;
                }
            }
            store_settings(&self.root, &next)?;
            if arm
                && next_mode == clipp_protocol::GameMode::Session
                && let Err(error) = self.capture.start_session()
            {
                store_settings(&self.root, &self.settings).map_err(|rollback| {
                    anyhow::anyhow!("{error:#}. Could not restore saved settings: {rollback:#}")
                })?;
                return Err(error);
            }
            Ok(())
        })();
        if let Err(e) = apply {
            #[cfg(windows)]
            let e = match self.tray.restore(shortcuts) {
                Ok(()) => e,
                Err(error) => {
                    anyhow::anyhow!("{e:#}. Could not signal shortcut restoration: {error:#}")
                }
            };
            #[cfg(not(windows))]
            let _ = self.tray.bind(&self.settings);
            if !restart {
                return Err(e);
            }
            let _ = self.capture.stop_input();
            self.collect();
            let e = super::replay::restart_failed(&self.root, &mut self.settings, e);
            if state.active && self.settings.replay_enabled {
                let _ = self
                    .capture
                    .start(&old_capture, self.selected_window.as_deref());
            }
            return Err(e);
        }
        let prefs = next.preferences.as_ref();
        let wanted = prefs
            .and_then(|p| p.library_folder.as_deref())
            .map(|dir| {
                dir.join(format!(
                    "clipp-rs-library-{}",
                    clipp_protocol::scope().unwrap_or_default()
                ))
            })
            .unwrap_or_else(|| self.root.clone());
        let limit = prefs
            .filter(|_| wanted == self.library_root)
            .map_or(0, |p| p.budget_gib);
        self.media.retention_days.store(
            if wanted == self.library_root {
                next.retention_days()
            } else {
                0
            },
            std::sync::atomic::Ordering::Release,
        );
        self.media
            .budget_gib
            .store(limit, std::sync::atomic::Ordering::Release);
        self.capture
            .set_replay_limit(next_capture.replay_buffer_seconds());
        if next.game_presets != self.settings.game_presets {
            self.capture.set_presets(&next.game_presets);
        }
        if next.target != self.settings.target || next.game_presets != self.settings.game_presets {
            self.game_finder = Default::default();
        }
        self.settings = next;
        #[cfg(windows)]
        if let Some(edit) = shortcuts {
            edit.commit();
        }
        // Release an automatic selection only after the new preset is saved.
        // Manually selected windows remain available for screenshots.
        self.selected_window =
            selected_window.filter(|_| !keep_auto || next_mode != clipp_protocol::GameMode::Off);
        self.last = "Capture settings saved".into();
        Ok(())
    }

    fn queue_media(&mut self, job: MediaJob) -> Result<()> {
        self.media.enqueue(job)?;
        self.last = "Library job queued".into();
        Ok(())
    }

    pub(super) fn command(&mut self, cmd: Command) -> Result<Value> {
        // Check and execute in one controller event. An IPC status read
        // cannot exclude an intervening source change from another client.
        let expected = match &cmd {
            Command::StartSession { expected_target }
            | Command::Screenshot { expected_target }
            | Command::Configure {
                expected_target, ..
            } => expected_target.as_deref(),
            _ => None,
        };
        ensure!(
            expected.is_none_or(|target| target == self.settings.target),
            "The capture source changed. Check the selected source and try again"
        );
        match cmd {
            #[cfg(unix)]
            Command::Quit => unreachable!("Quit is handled by the engine loop"),
            #[cfg(target_os = "linux")]
            Command::ForgetDisplay => crate::capture::display::forget(&self.root)?,
            #[cfg(target_os = "linux")]
            Command::SetStartAtLogin { enabled } => tray::autostart::set(enabled)?,
            #[cfg(target_os = "macos")]
            Command::SetStartAtLogin { enabled } => tray::autostart::set(enabled, &mut self.last)?,
            #[cfg(target_os = "macos")]
            Command::RequestCaptureAccess => crate::capture::Selector::request_access()?,
            Command::Status => return Ok(serde_json::to_value(self.status())?),
            Command::CheckForUpdates => self.updates.check()?,
            Command::SetUpdateChannel { allow_prereleases } => {
                self.updates.preferences(Some(allow_prereleases), None)?
            }
            Command::SetAutoUpdateCheck { enabled } => {
                self.updates.preferences(None, Some(enabled))?
            }
            Command::DownloadUpdate => self.updates.download()?,
            Command::CancelUpdate => self.updates.cancel()?,
            Command::InstallUpdate => self.updates.install()?,
            Command::Sources => {
                return Ok(serde_json::to_value(self.capture.sources(
                    &self.tray.windows,
                    self.selected_window.as_deref(),
                    &self.settings,
                )?)?);
            }
            Command::Configure { mut settings, .. } => {
                settings
                    .game_presets
                    .clone_from(&self.settings.game_presets);
                self.configure(*settings)?;
            }
            Command::SaveGamePreset { preset } => {
                preset.validate()?;
                let mut next = self.settings.clone();
                let key = clipp_protocol::executable_key(&preset.executable);
                if let Some(saved) = next
                    .game_presets
                    .iter_mut()
                    .find(|p| clipp_protocol::executable_key(&p.executable) == key)
                {
                    *saved = *preset;
                } else {
                    next.game_presets.push(*preset);
                }
                self.configure(next)?;
            }
            Command::RemoveGamePreset { executable } => {
                let mut next = self.settings.clone();
                let key = clipp_protocol::executable_key(&executable);
                next.game_presets
                    .retain(|p| clipp_protocol::executable_key(&p.executable) != key);
                self.configure(next)?;
            }
            Command::RegisterGame { path, name } => {
                crate::capture::games::register(&self.library_root, &path, &name)?;
                self.game_finder = Default::default();
                return Ok(json!({"registered":true}));
            }
            Command::Save { seconds } => {
                // The live run validates against the shared limit, including game overrides.
                self.capture.save(seconds, false)?;
                self.last = "Saving replay".into();
            }
            Command::Bookmark => {
                self.capture.bookmark()?;
                self.last = "Session bookmarked".into();
            }
            Command::Screenshot { .. } => {
                self.find_game()?;
                let selector = self
                    .capture
                    .screenshot(&self.settings.target, self.selected_window.as_deref())?;
                self.media.screenshot(
                    &self.library_root,
                    selector,
                    self.selected_window.clone(),
                )?;
                self.last = "Taking screenshot".into();
            }
            Command::StartSession { .. } => {
                self.find_game()?;
                let (settings, mode) =
                    super::effective(&self.settings, self.selected_window.as_deref());
                ensure!(
                    mode != clipp_protocol::GameMode::Off,
                    "Recording is off in this game’s preset"
                );
                let state = self.capture.state();
                if state.recording {
                    return Ok(json!({"accepted":true}));
                }
                let started = !state.active;
                if started {
                    self.capture
                        .start(&settings, self.selected_window.as_deref())?;
                }
                if let Err(e) = self.capture.start_session() {
                    if started {
                        let _ = self.capture.stop_input();
                    }
                    return Err(e);
                }
                self.last = "Session recording".into();
                self.recording_sound();
            }
            Command::StopSession => {
                self.capture.stop_session()?;
                if !self.settings.replay_enabled {
                    self.capture.stop_input()?;
                }
                self.last = "Finalizing session".into();
            }
            Command::Render { edit } => {
                if let EditOutput::Export { path } | EditOutput::Audio { path } = &edit.output {
                    local_path(path)?;
                }
                return Ok(json!({"pid": std::process::id(), "token": self.media.render(edit)?}));
            }
            Command::CancelRender { token } => self.media.cancel_render(token)?,
            Command::Import { path } => {
                local_path(&path)?;
                self.queue_media(MediaJob::Import(path))?;
            }
            Command::Export { id, path } => {
                local_path(&path)?;
                self.queue_media(MediaJob::Export { id, path })?;
            }
            Command::TrashBatch { action } => self.queue_media(MediaJob::TrashBatch(action))?,
            Command::Trash { id } => self.queue_media(MediaJob::Trash(id))?,
            Command::Purge { id } => self.queue_media(MediaJob::Purge(id))?,
            Command::Restore { id } => self.queue_media(MediaJob::Restore(id))?,
            Command::Favorite { .. }
            | Command::List { .. }
            | Command::Games { .. }
            | Command::Browse { .. }
            | Command::Detail { .. }
            | Command::GameNames { .. } => {
                anyhow::bail!("Library command sent to the recorder instead of the catalog worker")
            }
        }
        Ok(json!({"accepted":true}))
    }
}

#[test]
fn preset_status_matches_capture_settings_and_keeps_raw_audio_overrides() {
    use clipp_protocol::GamePreset;

    let settings = Settings {
        height: 1440,
        fps: 90,
        replay_seconds: 45,
        game_presets: vec![
            GamePreset {
                executable: "first.exe".into(),
                name: "First".into(),
                mode: GameMode::Session,
                fps: Some(30),
                microphone: Some(String::new()),
                ..Default::default()
            },
            GamePreset {
                executable: "second.exe".into(),
                name: "Second".into(),
                mode: GameMode::Off,
                resolution: Some([1280, 720]),
                replay_seconds: Some(60),
                desktop_audio: Some("device".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut capture = json!({});
    preset_status(&mut capture, &settings, None);
    assert_eq!(
        capture,
        json!({
            "preset_mode": "clips", "effective_quality": "1440p · 90 FPS",
            "effective_replay_seconds": 45
        })
    );
    for preset in &settings.game_presets {
        let mut effective = settings.clone();
        preset.apply(&mut effective);
        let mut capture = json!({});
        preset_status(&mut capture, &settings, Some(&preset.executable));
        assert_eq!(
            capture,
            json!({
                "preset_mode": preset.mode,
                "active_preset": preset.name,
                "effective_quality": format!("{}p · {} FPS", effective.height, effective.fps),
                "effective_replay_seconds": effective.replay_seconds,
                "preset_microphone": preset.microphone,
                "preset_system_audio": preset.desktop_audio
            })
        );
    }
}
