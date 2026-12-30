mod capture_settings;
mod commands;
mod preview;
mod replay;

use crate::{
    capture::{Binding, Capture, CaptureEvent},
    ipc::{self, Reply},
    media_process::media_dir,
    storage::{Library, data_root, settings::restore_settings},
    tray,
    updates::{self, Updates},
    work::{Media, MediaJob},
};
use anyhow::{Result, ensure};
use clipp_protocol::{Command, DEFAULT_SCREENSHOT_HOTKEY, Settings};
use std::{fs, path::PathBuf, sync::mpsc, time::Duration};

pub(crate) enum Event {
    Request(Box<Command>, Reply),
    #[cfg(windows)]
    PendingHotkey(Box<Event>, std::sync::Arc<std::sync::OnceLock<bool>>),
    Save,
    SaveAndBookmark,
    QuickPreview(Option<String>),
    SaveAndCopy,
    AlternateReplay(usize),
    Toggle,
    Bookmark,
    Screenshot,
    Quit,
    Notice(String),
    Updated(Box<Result<updates::Completion>>),
}

#[cfg(windows)]
impl Event {
    // The controller finishes the settings request before reading the next
    // event. Keep the original queue position without waiting on the tray.
    pub(crate) fn committed(self) -> Option<Self> {
        match self {
            Self::PendingHotkey(event, saved) => (saved.get() == Some(&true)).then_some(*event),
            event => Some(event),
        }
    }
}

fn shared_capture_key(
    recording: bool,
    seconds: u32,
    mut command: impl FnMut(Command) -> Result<serde_json::Value>,
) -> String {
    let bookmark = recording.then(|| command(Command::Bookmark));
    let replay = match command(Command::Save { seconds }) {
        Ok(_) => "Saving replay".into(),
        Err(error) => format!("Replay error: {error:#}"),
    };
    match bookmark {
        None => replay,
        Some(Ok(_)) => format!("Session bookmarked. {replay}"),
        Some(Err(error)) => format!("Bookmark error: {error:#}. {replay}"),
    }
}

struct Engine {
    game_finder: crate::capture::GameFinder,
    selected_window: Option<std::sync::Arc<Binding>>,
    root: PathBuf,
    library_root: PathBuf,
    settings: Settings,
    capture: Capture,
    media: Media,
    tray: tray::Tray,
    last: String,
    updates: Updates,
}
fn effective(
    settings: &Settings,
    window: Option<&Binding>,
) -> (Settings, clipp_protocol::GameMode) {
    let preset = settings.preset_for(window.and_then(|w| w.executable.as_deref()));
    let mut result = settings.clone();
    result.game_presets.clear();
    if let Some(preset) = preset {
        preset.apply(&mut result);
    }
    (
        result,
        preset.map_or(clipp_protocol::GameMode::Clips, |p| p.mode),
    )
}

impl Engine {
    fn replay_length(&self) -> u32 {
        self.settings
            .preset_for(
                self.selected_window
                    .as_ref()
                    .and_then(|w| w.executable.as_deref()),
            )
            .and_then(|p| p.replay_seconds)
            .unwrap_or(self.settings.replay_seconds)
    }
    fn find_game(&mut self) -> Result<()> {
        if self.settings.target != clipp_protocol::AUTO_GAME
            || self.capture.active()
            || self.selected_window.as_ref().is_some_and(|w| w.alive())
        {
            return Ok(());
        }
        self.selected_window =
            self.game_finder
                .find(&self.tray.windows, &self.library_root, &self.settings)?;
        if self.selected_window.is_some() && self.settings.replay_enabled {
            let (settings, mode) = effective(&self.settings, self.selected_window.as_deref());
            self.capture
                .start_armed(&settings, self.selected_window.as_deref(), mode)?;
        }
        Ok(())
    }

    fn recording_sound(&self) {
        if self
            .settings
            .recording_options
            .unwrap_or_default()
            .recording_sounds
        {
            tray::recording_sound();
        }
    }
    fn commit_update(&mut self, handoff: updates::Prepared) -> Result<()> {
        self.capture.check_update_exports(false)?;
        let check_installation = handoff.resume_guard()?;
        let prior = self.capture.state();
        let stopped = self.capture.stop();
        let saved = self.collect();
        let commit = (|| {
            stopped?;
            ensure!(saved, "Could not finalize the recording. Setup was skipped");
            self.capture.check_update_exports(true)?;
            self.media.flush()?;
            handoff.commit()
        })();
        updates::resume_after_failure(commit, || {
            // Even idle automatic replay could start a new encoder on the
            // next game detection tick. Pause it if the old bundle is gone.
            check_installation()
                .map_err(|error| replay::restart_failed(&self.root, &mut self.settings, error))?;
            if !prior.active {
                return Ok(());
            }
            let (settings, _) = effective(&self.settings, self.selected_window.as_deref());
            self.capture
                .start(&settings, self.selected_window.as_deref())
                .map_err(|error| replay::restart_failed(&self.root, &mut self.settings, error))?;
            if prior.recording {
                self.capture.start_session()?;
            }
            Ok(())
        })
    }
    fn note(&mut self, text: String) {
        // Keep the reason recording stopped visible after a recovered session is indexed.
        if text.starts_with("Saved ") && self.last.starts_with("Capture error:") {
            return;
        }
        if text.starts_with("Saved ") || text.to_lowercase().contains("error") {
            self.tray.notify(&text)
        }
        self.last = text;
    }
    fn collect(&mut self) -> bool {
        // Explicit stops (including a normal quit) finish before poll.
        // Only a live run ending inside poll represents an interruption.
        let was_active = self.capture.active();
        let mut saved = true;
        for event in self.capture.poll() {
            match event {
                CaptureEvent::Completed { path, kind, copy } => {
                    self.recording_sound();
                    if let Err(e) = self.media.enqueue(MediaJob::Recording(path, kind, copy)) {
                        self.media.rescan();
                        self.note(format!(
                            "{e}. Saved file will be indexed in the background."
                        ))
                    }
                }
                CaptureEvent::Error(s) => {
                    saved = false;
                    self.note(format!("Capture error: {s}"));
                }
            }
        }
        if was_active
            && !self.capture.active()
            && crate::capture::replay_policy().pause_on_source_loss
            && let Err(error) = replay::pause_after_interruption(
                &self.root,
                &mut self.settings,
                self.selected_window.as_deref(),
            )
        {
            self.note(format!(
                "{}. Replay stopped, but could not save the change: {error:#}",
                self.last
            ));
            saved = false;
        }
        saved
    }
}

pub(crate) fn run() -> Result<()> {
    let root = data_root()?;
    fs::create_dir_all(&root)?;
    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("engine.lock"))?;
    match lease.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    // Setup independently takes the recorder lease. Damaged update metadata must not disable capture.
    if clipp_protocol::installation_in_progress() {
        return Ok(());
    }
    let tools = media_dir()?;
    let (events, rx) = mpsc::sync_channel(32);
    let tray = tray::spawn(events.clone())?;
    let (mut settings, source_notice) = restore_settings(&root)?;
    let defaults = clipp_protocol::Preferences::default();
    let prefs = settings.preferences.as_ref().unwrap_or(&defaults);
    let mut storage_notice = None;
    let library_root = match prefs.library_folder.as_deref() {
        Some(folder) if folder.is_dir() => {
            folder.join(format!("clipp-rs-library-{}", clipp_protocol::scope()?))
        }
        Some(_) => {
            storage_notice = Some(
                "Recording folder is disconnected. Showing the default library; replay is paused."
                    .to_owned(),
            );
            settings.replay_enabled = false;
            root.clone()
        }
        None => root.clone(),
    };
    let library = Library::open(
        library_root.clone(),
        tools.join(clipp_protocol::media::executable("ffmpeg")),
        tools.join(clipp_protocol::media::executable("ffprobe")),
    )
    .map_err(anyhow::Error::msg)?;
    let retention = if storage_notice.is_none() {
        settings.retention_days()
    } else {
        0
    };
    let media = Media::new(library, events.clone(), retention)?;
    media.budget_gib.store(
        if storage_notice.is_none() {
            prefs.budget_gib
        } else {
            0
        },
        std::sync::atomic::Ordering::Release,
    );
    let reader = Library::open_catalog(library_root.clone()).map_err(anyhow::Error::msg)?;
    let mut last = source_notice.unwrap_or("Ready").to_string();
    // Window choices are valid only in the recorder that issued them.
    if settings.target.starts_with("window:") {
        settings.target = "window:0".into();
        settings.replay_enabled = false;
        last = "Select the window again to resume capture".into();
    }
    #[cfg(unix)]
    if let Some(notice) = crate::capture::Selector::restore_display(&mut settings) {
        settings.replay_enabled = false;
        last = notice.into();
        if let Err(error) = crate::storage::settings::store_settings(&root, &settings) {
            last.push_str(&format!(". Could not save the change: {error:#}"));
        }
    }
    settings
        .screenshot_hotkey
        .get_or_insert_with(|| DEFAULT_SCREENSHOT_HOTKEY.to_owned());
    if let Err(e) = tray::bind_initial(&mut settings, |candidate| tray.bind_saved(candidate)) {
        last = format!("Shortcut error: {e}");
        tray.notify(&last);
    }
    let mut capture = Capture::new(library_root.clone(), tools)?;
    capture.set_presets(&settings.game_presets);
    if settings.replay_enabled
        && settings.target != clipp_protocol::AUTO_GAME
        && let Err(e) = capture.start(&settings, None)
    {
        let error = replay::restart_failed(&root, &mut settings, e);
        last = format!("Capture error: {error:#}");
        tray.notify(&last);
    }
    let mut engine = Engine {
        game_finder: Default::default(),
        selected_window: None,
        updates: Updates::new(&root, events.clone()),
        root,
        library_root,
        settings,
        capture,
        media,
        tray,
        last: storage_notice.unwrap_or(last),
    };
    let presence = crate::discord::Presence::start(&engine.root);
    let server = ipc::serve(reader, engine.media.revision.clone(), events.clone())?;
    let preview = preview::Launcher::default();
    loop {
        engine.collect();
        if engine.settings.replay_enabled
            && let Err(e) = engine.find_game()
        {
            #[cfg(target_os = "macos")]
            let e = replay::restart_failed(&engine.root, &mut engine.settings, e);
            engine.note(format!("Game capture error: {e:#}"));
        }
        let state = engine.capture.state();
        if let Some(presence) = &presence {
            presence.update(
                &engine.settings,
                state.active,
                state.recording,
                engine.capture.game_key(&engine.settings),
            );
        }
        engine.tray.set_capture_state(state.active, state.recording);
        let timeout = if state.active || state.pending_exports > 0 {
            Some(Duration::from_millis(100))
        } else if engine.settings.replay_enabled
            && engine.settings.target == clipp_protocol::AUTO_GAME
        {
            Some(Duration::from_secs(2))
        } else {
            None
        };
        let event = if let Some(timeout) = timeout {
            match rx.recv_timeout(timeout) {
                Ok(e) => e,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => break,
            }
        } else {
            rx.recv()?
        };
        #[cfg(windows)]
        let Some(event) = event.committed() else {
            continue;
        };
        match event {
            Event::Quit => break,
            Event::QuickPreview(activation_token) => {
                if let Err(error) = preview.open(
                    &engine.library_root,
                    &engine.settings,
                    activation_token,
                    events.clone(),
                ) {
                    engine.note(format!("Preview error: {error:#}"));
                }
            }
            Event::Updated(result) => {
                if let Some(ready) = engine.updates.finish(*result) {
                    match engine.commit_update(ready) {
                        Ok(()) => break,
                        Err(error) => {
                            engine.updates.failed(&error);
                            engine.note(format!("Update stopped. {error:#}"));
                        }
                    }
                }
            }
            Event::Notice(s) => engine.note(s),
            Event::Request(cmd, reply) => {
                if !reply.is_closed() {
                    #[cfg(unix)]
                    if matches!(*cmd, Command::Quit) {
                        let _ = reply.send(Ok(serde_json::json!({"accepted":true})));
                        break;
                    }
                    let result = engine.command(*cmd).map_err(|e| format!("{e:#}"));
                    if let Err(e) = &result {
                        engine.note(e.clone())
                    }
                    let _ = reply.send(result);
                }
            }
            Event::SaveAndCopy => match engine.capture.save(engine.replay_length(), true) {
                Ok(()) => engine.last = "Saving replay".into(),
                Err(e) => engine.note(format!("Recorder error: {e:#}")),
            },
            Event::SaveAndBookmark => {
                let message =
                    shared_capture_key(state.recording, engine.replay_length(), |command| {
                        engine.command(command)
                    });
                engine.note(message);
            }
            action => {
                let result = match action {
                    Event::Save => engine.command(Command::Save {
                        seconds: engine.replay_length(),
                    }),
                    Event::AlternateReplay(index) => {
                        let (key, seconds) = engine.settings.alternate_replays()[index];
                        if key.trim().is_empty() {
                            continue;
                        }
                        engine.command(Command::Save { seconds })
                    }
                    Event::Bookmark => engine.command(Command::Bookmark),
                    Event::Screenshot => engine.command(Command::Screenshot {
                        expected_target: None,
                    }),
                    Event::Toggle if state.recording => engine.command(Command::StopSession),
                    Event::Toggle => engine.command(Command::StartSession {
                        expected_target: None,
                    }),
                    _ => unreachable!(),
                };
                if let Err(e) = result {
                    engine.note(format!("Recorder error: {e:#}"))
                }
            }
        }
    }
    // Release queued requests and senders before joining the command server.
    drop(preview);
    drop(rx);
    if let Some(presence) = presence {
        presence.shutdown();
    }
    let stopped = engine.capture.stop();
    let commands = server.stop();
    engine.collect();
    engine.media.finish();
    engine.tray.close();
    stopped.and(commands)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_recovery_details_survive_recording_restart_failure() -> Result<()> {
        updates::resume_after_failure(Ok(()), || panic!("restart after successful update"))?;
        let update = anyhow::anyhow!("Previous AppImage at backup").context("Rollback failed");
        let error = updates::resume_after_failure(Err(update), || {
            Err(anyhow::anyhow!("source lost").context("Replay paused"))
        })
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("Rollback failed: Previous AppImage at backup"));
        assert!(message.contains("Replay paused: source lost"));
        Ok(())
    }

    #[test]
    fn shared_key_reports_each_requested_action() {
        for recording in [false, true] {
            for full_bookmarks in [false, true] {
                for full_queue in [false, true] {
                    let mut actions = Vec::new();
                    let outcome = shared_capture_key(recording, 30, |command| {
                        match command {
                            Command::Bookmark => {
                                actions.push("bookmark");
                                ensure!(!full_bookmarks, "bookmark limit");
                            }
                            Command::Save { seconds: 30 } => {
                                actions.push("save");
                                ensure!(!full_queue, "export queue full");
                            }
                            _ => panic!("unexpected command"),
                        }
                        Ok(serde_json::Value::Null)
                    });
                    assert_eq!(
                        actions,
                        if recording {
                            &["bookmark", "save"][..]
                        } else {
                            &["save"]
                        }
                    );
                    assert_eq!(
                        outcome.contains("bookmark limit"),
                        recording && full_bookmarks
                    );
                    assert_eq!(
                        outcome.contains("Session bookmarked"),
                        recording && !full_bookmarks
                    );
                    assert_eq!(outcome.contains("export queue full"), full_queue);
                    assert_eq!(outcome.contains("Saving replay"), !full_queue);
                }
            }
        }
    }
}
