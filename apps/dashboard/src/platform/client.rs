mod startup;
#[cfg(target_os = "macos")]
pub(super) use startup::start_recorder;

use crate::{AppPage, Dashboard, Shortcuts};
use anyhow::{Context, Result};
use clipp_protocol::{
    Clip, ClipEdit, Command, RenderState, Settings, Sources, Status, UpdatePhase, cancel_render,
    request,
};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::Duration;

pub enum Job {
    Connect,
    Microphone(String),
    Settings(Box<(Settings, Settings)>),
    Favorite(String, bool),
    Preset(Command),
    SaveShortcuts(Shortcuts),
    Request(Command),
    Render(Box<ClipEdit>, RenderHandle),
    CheckRenderCancel,
    Updater(Command),
    Sources,
    RefreshCaptureSources,
    Browse(PageRequest),
    Detail { id: String, token: u64 },
    Stop,
}

#[derive(Clone, Default, PartialEq)]
pub struct Browse {
    pub view: AppPage,
    pub number: u32,
    pub kind_index: i32,
    pub query: String,
    pub games: Vec<String>,
    pub oldest_first: bool,
    pub largest_first: bool,
}

#[derive(Default)]
pub struct PageRequest {
    pub token: u64,
    pub browse: Browse,
}

#[derive(Default)]
pub struct Page {
    pub number: u32,
    pub clips: Vec<Clip>,
    pub has_next: bool,
    pub games: Vec<String>,
    pub catalog: Vec<clipp_protocol::GameSummary>,
}

pub enum Update {
    TrashSettled(usize),
    Connecting,
    // No job key if the user cancelled before submission.
    Render(Result<Option<(u32, u64)>, String>),
    Favorite(String, Result<(), String>),
    Offline(String),
    Status(Box<Status>),
    UpdaterResult(Result<(), String>),
    PresetResult(std::path::PathBuf, bool, Result<(), String>),
    SettingsResult(Result<(), String>),
    MicrophoneResult {
        status: Option<Box<Status>>,
        result: Result<(), String>,
        from_settings: bool,
    },
    ShortcutsResult(Result<(), String>),
    Library {
        token: u64,
        page: Page,
    },
    Detail {
        token: u64,
        result: Result<Clip, String>,
    },
    Sources(Sources),
    Message(String),
}

// The worker owns cancellation even if the UI exits before dispatching the reply.
#[derive(Clone, Default)]
pub struct RenderHandle(Arc<AtomicBool>);

pub(crate) struct ActiveRender {
    key: (u32, u64),
    handle: RenderHandle,
}

impl ActiveRender {
    pub(crate) fn check_cancel(
        &self,
        cancel: impl FnOnce(u32, u64) -> Result<()>,
        send: impl Fn(Update),
    ) {
        if self.handle.0.swap(false, Ordering::AcqRel)
            && let Err(error) = cancel(self.key.0, self.key.1)
        {
            send(Update::Message(error.to_string()));
        }
    }

    fn running(&self, status: &Status) -> bool {
        status.render.as_ref().is_some_and(|job| {
            self.key == (status.pid, job.token) && matches!(job.state, RenderState::Running(_))
        })
    }
}

impl RenderHandle {
    pub fn cancel(&self, jobs: &SyncSender<Job>) {
        // A full queue already guarantees the worker will wake up.
        if !self.0.swap(true, Ordering::AcqRel) {
            let _ = jobs.try_send(Job::CheckRenderCancel);
        }
    }

    pub(crate) fn submit(
        self,
        edit: Box<ClipEdit>,
        request: impl FnOnce(&Command) -> Result<serde_json::Value>,
        cancel: impl FnOnce(u32, u64) -> Result<()>,
        send: impl Fn(Update),
    ) -> Option<ActiveRender> {
        if self.0.load(Ordering::Acquire) {
            send(Update::Render(Ok(None)));
            return None;
        }
        let result = request(&Command::Render { edit }).and_then(|reply| {
            let pid = u32::try_from(reply["pid"].as_u64().context("Missing recorder PID")?)?;
            let token = reply["token"].as_u64().context("Missing render token")?;
            Ok((pid, token))
        });
        match result {
            Ok(key) => {
                let active = ActiveRender { key, handle: self };
                active.check_cancel(cancel, &send);
                send(Update::Render(Ok(Some(key))));
                Some(active)
            }
            Err(error) => {
                send(Update::Render(Err(error.to_string())));
                None
            }
        }
    }
}

pub struct Client {
    pub jobs: SyncSender<Job>,
    pub updates: Receiver<Update>,
    pub worker: Worker,
    pub attach: SyncSender<slint::Weak<Dashboard>>,
    pub acceleration: Option<bool>,
}

pub struct Worker {
    thread: thread::JoinHandle<()>,
    cancel_startup: mpsc::Sender<()>,
}

impl Worker {
    pub fn stop(self, jobs: &SyncSender<Job>) {
        // Wake a pending launch even if the job queue is full. Stop still
        // follows any edits already queued for a connected recorder.
        drop(self.cancel_startup);
        let _ = jobs.send(Job::Stop);
        let _ = self.thread.join();
    }
}

pub fn start() -> Result<Client> {
    let (cancel_startup, closing) = mpsc::channel();
    let (choice, preference) = mpsc::sync_channel(1);
    let (attach, window) = mpsc::sync_channel::<slint::Weak<Dashboard>>(1);
    let (job_tx, jobs) = mpsc::sync_channel(16);
    let (updates, update_rx) = mpsc::sync_channel(16);
    let worker = thread::Builder::new()
        .name("dashboard-ipc".into())
        .spawn(move || {
            // Select Slint's renderer from the first recorder reply, before creating the window.
            let initial = startup::connect(&closing);
            let _ = choice.send(
                initial
                    .as_ref()
                    .ok()
                    .and_then(|s| s.dashboard_hardware_acceleration),
            );
            let Ok(ui) = window.recv() else { return };
            run(jobs, initial, closing, move |update| {
                if updates.send(update).is_ok() {
                    let _ = ui.upgrade_in_event_loop(|ui| ui.invoke_dispatch());
                }
            });
        })?;
    // A slow recorder must not block access to the offline dashboard.
    let acceleration = preference
        .recv_timeout(Duration::from_secs(2))
        .ok()
        .flatten();
    Ok(Client {
        jobs: job_tx,
        updates: update_rx,
        worker: Worker {
            thread: worker,
            cancel_startup,
        },
        attach,
        acceleration,
    })
}

// Combine only adjacent reads. Never reorder writes, recorder commands or Stop.
fn latest_browse(
    mut next: PageRequest,
    jobs: &Receiver<Job>,
    pending: &mut Option<Job>,
) -> PageRequest {
    while let Ok(job) = jobs.try_recv() {
        match job {
            Job::Browse(newer) => next = newer,
            other => {
                *pending = Some(other);
                break;
            }
        }
    }
    next
}

fn run(jobs: Receiver<Job>, initial: Result<Status>, closing: Receiver<()>, send: impl Fn(Update)) {
    let mut initial = Some(initial);
    let mut pending = None;
    let mut revision = None;
    let mut pending_trash = 0;
    let mut connected = false;
    let mut status_before: Option<Status> = None;
    let mut render: Option<ActiveRender> = None;
    let mut browse = PageRequest::default();
    loop {
        let job = if pending.is_some() {
            pending.take()
        } else if connected {
            let interval = if pending_trash > 0 {
                Duration::from_millis(150)
            } else if status_before.as_ref().is_some_and(|status| {
                matches!(
                    status.render.as_ref().map(|r| &r.state),
                    Some(clipp_protocol::RenderState::Running(_))
                ) || matches!(
                    status.update.phase,
                    UpdatePhase::Checking | UpdatePhase::Downloading | UpdatePhase::Installing
                )
            }) {
                Duration::from_millis(300)
            } else {
                Duration::from_secs(2)
            };
            match jobs.recv_timeout(interval) {
                Ok(job) => Some(job),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match jobs.recv() {
                Ok(job) => Some(job),
                Err(_) => return,
            }
        };
        if let Some(active) = &render {
            active.check_cancel(cancel_render, &send);
        }
        let connect = matches!(job, Some(Job::Connect));
        let mut after_status = None;
        let mut microphone = None;
        match job {
            Some(Job::Stop) => return,
            Some(Job::Connect) => send(Update::Connecting),
            Some(Job::Settings(edit)) => {
                let (before, after) = *edit;
                let microphone_changed = before.microphone != after.microphone;
                let result = configure(|settings| {
                    crate::features::settings::apply_edit(settings, &before, after)
                });
                if microphone_changed {
                    microphone = Some((result, true));
                } else {
                    after_status = Some(Update::SettingsResult(result));
                }
            }
            Some(Job::Microphone(id)) => {
                let result = configure(|settings| {
                    settings.microphone = id;
                    Ok(())
                });
                microphone = Some((result, false));
            }
            Some(Job::SaveShortcuts(shortcuts)) => {
                let result = configure(|settings| {
                    shortcuts.apply(settings);
                    Ok(())
                });
                after_status = Some(Update::ShortcutsResult(result));
            }
            Some(Job::Render(edit, handle)) => {
                render = handle.submit(edit, request, cancel_render, &send);
            }
            Some(Job::CheckRenderCancel) => {}
            Some(Job::Request(command)) => {
                if matches!(command, Command::TrashBatch { .. }) {
                    pending_trash += 1;
                }
                if let Err(e) = request(&command) {
                    send(Update::Message(e.to_string()));
                }
            }
            Some(Job::Favorite(id, enabled)) => {
                let result = request(&Command::Favorite {
                    id: id.clone(),
                    enabled,
                })
                .map(|_| ())
                .map_err(|e| e.to_string());
                if result.is_err() {
                    revision = None;
                }
                send(Update::Favorite(id, result));
            }
            Some(Job::Preset(command)) => {
                let (path, removed) = match &command {
                    Command::SaveGamePreset { preset } => (preset.executable.clone(), false),
                    Command::RemoveGamePreset { executable } => (executable.clone(), true),
                    _ => unreachable!(),
                };
                after_status = Some(Update::PresetResult(
                    path,
                    removed,
                    request(&command).map(|_| ()).map_err(|e| e.to_string()),
                ));
            }
            Some(Job::Updater(command)) => {
                let result = request(&command).map(|_| ()).map_err(|e| e.to_string());
                after_status = Some(Update::UpdaterResult(result));
            }
            Some(Job::Sources | Job::RefreshCaptureSources) => {
                // Only an explicit refresh in Capture may request access.
                // Initial connection, navigation, quick menu and Audio stay silent.
                #[cfg(target_os = "macos")]
                if matches!(job, Some(Job::RefreshCaptureSources))
                    && let Err(error) = request(&Command::RequestCaptureAccess)
                {
                    send(Update::Message(error.to_string()));
                }
                match sources() {
                    Ok(value) => send(Update::Sources(value)),
                    Err(error) => send(Update::Message(error.to_string())),
                }
            }
            Some(Job::Browse(next)) => {
                browse = latest_browse(next, &jobs, &mut pending);
                revision = None;
                if let Some(current) = &status_before {
                    refresh_page(&mut browse, &mut revision, current, &send);
                }
                // Offline navigation only changes the view for the next successful status.
                continue;
            }
            Some(Job::Detail { id, token }) => send(Update::Detail {
                token,
                result: detail(id).map_err(|error| error.to_string()),
            }),
            None => {}
        }

        let result = if connect {
            initial.take().unwrap_or_else(|| startup::connect(&closing))
        } else {
            status()
        };
        // Status.last_event can report the same rejection. Deliver it with the
        // result so retry is available before a library refresh can block.
        let publish = |status| {
            if let Some((result, from_settings)) = microphone {
                send(Update::MicrophoneResult {
                    status,
                    result,
                    from_settings,
                });
            } else if let Some(status) = status {
                send(Update::Status(status));
            }
        };
        match result {
            Ok(status) => {
                render = render.filter(|active| active.running(&status));
                let first_connection = !connected;
                connected = true;
                publish(
                    (status_before.as_ref() != Some(&status)).then(|| Box::new(status.clone())),
                );
                // An accepted command can still be waiting on the media worker.
                // Reconcile exactly the requests sent before this idle status.
                if pending_trash > 0 && status.jobs == 0 {
                    send(Update::TrashSettled(std::mem::take(&mut pending_trash)));
                    revision = None;
                }
                refresh_page(&mut browse, &mut revision, &status, &send);
                status_before = Some(status);
                if first_connection {
                    match sources() {
                        Ok(value) => send(Update::Sources(value)),
                        Err(error) => send(Update::Message(format!(
                            "Could not load capture sources. {error}"
                        ))),
                    }
                }
            }
            Err(error) => {
                connected = false;
                status_before = None;
                revision = None;
                send(Update::Offline(error.to_string()));
                publish(None);
            }
        }
        if let Some(update) = after_status {
            send(update);
        }
    }
}

fn configure(edit: impl FnOnce(&mut Settings) -> Result<()>) -> Result<(), String> {
    let mut settings = status().map_err(|e| e.to_string())?.settings;
    let expected_target = Some(settings.target.clone());
    edit(&mut settings).map_err(|e| e.to_string())?;
    request(&Command::Configure {
        expected_target,
        settings: Box::new(settings),
    })
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn status() -> Result<Status> {
    decode_status(request(&Command::Status)?)
}

fn decode_status(reply: serde_json::Value) -> Result<Status> {
    let mut status: Status = serde_json::from_value(reply)?;
    status.settings.screenshot_hotkey = status.screenshot_hotkey.take();
    status.settings.preview_hotkey = status.preview_hotkey.take();
    status.settings.discord_game = status.discord_game;
    status.settings.discord_presence = status.discord_presence;
    status.settings.start_clips_muted = status.start_clips_muted;
    status.settings.playback_volume = status.playback_volume;
    status.settings.theme = status.theme;
    status.settings.trash_retention_days = status.trash_retention_days;
    status.settings.dashboard_hardware_acceleration = status.dashboard_hardware_acceleration;
    status.settings.preferences = status.preferences.take();
    status.settings.replay_options = status.replay_options.take();
    status.settings.recording_options = status.recording_options;
    status.settings.encoding = status.encoding;
    Ok(status)
}

fn sources() -> Result<Sources> {
    Ok(serde_json::from_value(request(&Command::Sources)?)?)
}

fn detail(id: String) -> Result<Clip> {
    Ok(serde_json::from_value(request(&Command::Detail { id })?)?)
}

fn refresh_page(
    request: &mut PageRequest,
    revision: &mut Option<(u32, u64)>,
    status: &Status,
    send: impl Fn(Update),
) {
    let marker = (status.pid, status.library_revision);
    if *revision == Some(marker) {
        return;
    }
    match read_page(&request.browse, status.settings.screenshot_hotkey.is_some()) {
        Ok(page) => {
            *revision = Some(marker);
            request.browse.number = page.number;
            send(Update::Library {
                token: request.token,
                page,
            });
        }
        Err(error) => send(Update::Message(format!("Could not load clips. {error}"))),
    }
}

fn read_page(browse: &Browse, screenshot_support: bool) -> Result<Page> {
    const SIZE: u32 = 24;
    let mut number = browse.number;
    loop {
        if browse.view == AppPage::Games {
            let (total, catalog): (u64, Vec<clipp_protocol::GameSummary>) =
                serde_json::from_value(request(&Command::Games {
                    query: browse.query.clone(),
                    offset: number.saturating_mul(SIZE),
                    limit: SIZE,
                })?)?;
            let last = (total.saturating_sub(1) / u64::from(SIZE)) as u32;
            if number > last {
                number = last;
                continue;
            }
            return Ok(Page {
                number,
                has_next: number < last,
                catalog,
                ..Page::default()
            });
        }
        let clipp_protocol::Page {
            mut clips,
            total,
            mut games,
        } = serde_json::from_value(request(&Command::Browse {
            trashed: browse.view == AppPage::Trash,
            offset: number.saturating_mul(SIZE),
            limit: SIZE,
            query: browse.query.clone(),
            game: match browse.games.as_slice() {
                [only] => only.clone(),
                _ => String::new(),
            },
            games: if browse.games.len() > 1 {
                browse.games.clone()
            } else {
                Vec::new()
            },
            kind: match (browse.view, browse.kind_index) {
                (AppPage::Favorites, _) => "favorites",
                (AppPage::Screenshots, _) | (AppPage::Trash, 3) => "screenshot",
                (AppPage::Sessions, 1) => "unmarked_sessions",
                (AppPage::Sessions, _) | (_, 2) => "session",
                (_, 1) => "clip",
                (AppPage::Trash, _) if screenshot_support => "all_media",
                _ => "",
            }
            .into(),
            oldest_first: browse.oldest_first,
            largest_first: browse.largest_first,
        })?)?;
        let last =
            (total.saturating_sub(1) / u64::from(SIZE)).min(u64::from(u32::MAX / SIZE)) as u32;
        if number > last {
            number = last;
            continue;
        }
        clips.truncate(SIZE as usize);
        while !games.is_empty() && games.len().is_multiple_of(clipp_protocol::GAME_PAGE_SIZE) {
            let more: Vec<String> = serde_json::from_value(request(&Command::GameNames {
                trashed: browse.view == AppPage::Trash,
                after: games.last().unwrap().clone(),
            })?)?;
            if more.is_empty() {
                break;
            }
            games.extend(more);
        }
        return Ok(Page {
            number,
            clips,
            has_next: number < last,
            games,
            catalog: Vec::new(),
        });
    }
}

#[test]
fn normalized_status_detects_independent_changes_from_legacy_replies() -> Result<()> {
    use serde_json::json;

    let legacy = json!({
        "pid": 1, "settings": {}, "capture": {}, "last_event": "",
        "library_revision": 0, "jobs": 0
    });
    let before = decode_status(legacy.clone())?;
    assert!(before.settings.screenshot_hotkey.is_none());
    assert!(before.render.is_none());
    let changes = json!({
        "pid": 2, "settings": {"fps": 30}, "capture": {"active": true},
        "last_event": "Saved", "library_revision": 1, "jobs": 1,
        "game_presets": [], "preferences": {"budget_gib": 25},
        "render": {"token": 7, "state": {"running": 20}},
        "update": clipp_protocol::UpdateStatus {
            phase: UpdatePhase::Checking, ..Default::default()
        },
        "screenshot_hotkey": "", "recording_options": {}, "encoding": {},
        "discord_presence": false, "discord_game": false, "start_clips_muted": false,
        "playback_volume": 0, "theme": "oled", "dashboard_hardware_acceleration": false,
        "trash_retention_days": 0, "replay_options": {"buffer_seconds": 367}
    });
    for (field, value) in changes.as_object().unwrap() {
        let mut reply = legacy.clone();
        reply[field] = value.clone();
        let changed = decode_status(reply.clone())?;
        assert_ne!(before, changed, "{field}");
        assert_eq!(changed, decode_status(reply)?, "{field}");
    }

    for key in ["", "F7"] {
        let mut reply = legacy.clone();
        reply["screenshot_hotkey"] = json!(key);
        let wire = serde_json::to_value(serde_json::from_value::<Status>(reply)?)?;
        assert_eq!(wire["screenshot_hotkey"], key);
        assert!(wire["settings"].get("screenshot_hotkey").is_none());
        let status = decode_status(wire)?;
        assert_eq!(status.settings.screenshot_hotkey.as_deref(), Some(key));
        assert!(status.screenshot_hotkey.is_none());
    }
    Ok(())
}

#[test]
fn rapid_browsing_stops_at_the_first_non_navigation_job() {
    let (tx, rx) = mpsc::channel();
    let page = |number, token| PageRequest {
        token,
        browse: Browse {
            number,
            ..Default::default()
        },
    };
    tx.send(Job::Browse(page(2, 12))).unwrap();
    tx.send(Job::Favorite("clip".into(), true)).unwrap();
    tx.send(Job::Browse(page(3, 13))).unwrap();
    let mut pending = None;
    let latest = latest_browse(page(1, 11), &rx, &mut pending);
    assert_eq!((latest.browse.number, latest.token), (2, 12));
    assert!(matches!(pending, Some(Job::Favorite(_, true))));
    assert!(matches!(rx.try_recv(), Ok(Job::Browse(b)) if b.browse.number == 3 && b.token == 13));
}
