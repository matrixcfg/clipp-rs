mod editor;
mod events;
mod library;
mod navigation;
mod playback;
mod presets;
mod previews;
mod quick_preview;
mod recorder;
mod resize;
#[cfg(test)]
mod settings_tests;
mod updates;

use crate::{
    Dashboard,
    platform::{
        client::{self, Browse, Job, Page, Update},
        frame,
        installation::Installation,
        player::{PlaybackRuntime, Player},
    },
};
use anyhow::{Result, ensure};
use clipp_protocol::{Clip, Command, Settings, Sources, UpdateStatus};
use navigation::{DetailRequest, History};
use slint::{ComponentHandle, SharedString, Timer};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};

struct App {
    jobs: SyncSender<Job>,
    updates: Receiver<Update>,
    client_thread: Option<client::Worker>,
    closing: bool,
    settings: Option<Settings>,
    settings_choices: crate::features::settings::SavedChoices,
    submitted_settings: Option<Settings>,
    pending_settings: usize,
    installation: Installation,
    update: UpdateStatus,
    checked_on_launch: bool,
    last_event: String,
    browse: Browse,
    browse_token: u64,
    page: Page,
    thumbnails: crate::features::library::Thumbnails,
    #[cfg(target_os = "linux")]
    drag: Option<crate::platform::drag::Drag>,
    details: crate::features::library::Loader,
    pending_trash: std::collections::VecDeque<clipp_protocol::TrashAction>,
    pending_favorites: std::collections::HashMap<String, (usize, bool)>,
    sources: Sources,
    sources_checked: Option<std::time::Instant>,
    preset_microphone: recorder::PresetDevice,
    preset_system_audio: recorder::PresetDevice,
    presets: Vec<clipp_protocol::GamePreset>,
    preset_editor: Option<presets::Editor>,
    pending_presets: std::collections::HashMap<String, presets::Pending>,
    preset_name_drafts: std::collections::HashMap<String, SharedString>,
    history: History,
    pending_clip: Option<String>,
    next_detail: u64,
    requested_clip: Option<DetailRequest>,
    selected: Option<Clip>,
    editor: Option<editor::Session>,
    render: editor::Output,
    player: Option<Player>,
    editor_retry: editor::Retry,
    last_audible_volume: u8,
    player_timer: Timer,
    preview: Option<crate::platform::preview::Preview>,
    audible_preview: Option<SharedString>,
    media: Option<PlaybackRuntime>,
    preview_timer: Timer,
    preview_leave: Timer,
    search_timer: Timer,
    mic_timer: Timer,
    meter: Option<crate::platform::microphone::Meter>,
}

pub(crate) fn run() -> Result<()> {
    let mut args = std::env::args().skip(1).peekable();
    if args.next_if(|arg| arg == "--quick-preview").is_some() {
        ensure!(args.next().is_none(), "Unexpected preview arguments");
        if clipp_protocol::installation_in_progress() {
            return Ok(());
        }
        return quick_preview::run();
    }
    #[cfg(target_os = "macos")]
    if args.next_if(|arg| arg == "--check-application").is_some() {
        ensure!(args.next().is_none(), "Unexpected startup check arguments");
        // The previous dashboard and recorder still own their instance locks.
        // Exercise the software fallback without showing a window or connecting.
        let _ui = create_dashboard(false)?;
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    if args.next_if(|arg| arg == "--login").is_some() {
        ensure!(args.next().is_none(), "Unexpected login arguments");
        return crate::platform::start_at_login();
    }
    #[cfg(unix)]
    if args.next_if(|arg| arg == "--after-update").is_some() {
        // Existing launchers pass only the flag. A recorder that starts
        // the replacement directly can also identify itself as the parent.
        let recorder = args
            .next_if(|arg| !arg.starts_with("--"))
            .map(|pid| pid.parse())
            .transpose()?;
        frame::wait_for_exit(recorder)?;
    }
    let software = args.next_if(|arg| arg == "--software-rendering").is_some();
    let clip = match args.next().as_deref() {
        None => None,
        Some("--play") => {
            let id = args.next().unwrap_or_default();
            ensure!(
                !id.is_empty() && id.len() <= 128 && args.next().is_none(),
                "Usage: clipp-dashboard [--play CLIP-ID]"
            );
            Some(id)
        }
        _ => anyhow::bail!("Usage: clipp-dashboard [--play CLIP-ID]"),
    };
    if clipp_protocol::installation_in_progress() {
        return Ok(());
    }
    let marker = frame::instance_marker()?;
    let Some(instance) = frame::acquire_instance(&marker, clip.as_deref())? else {
        return Ok(());
    };
    if clipp_protocol::installation_in_progress() {
        return Ok(());
    }
    #[cfg(windows)]
    let _com = crate::platform::ComApartment::init()?;
    let client = client::start()?;
    let accelerated = !software && client.acceleration == Some(true);
    let ready = Rc::new(std::cell::Cell::new(false));
    launch_dashboard(
        accelerated,
        &ready,
        || run_window(marker, clip.clone(), client, accelerated, ready.clone()),
        || {
            drop(instance);
            software_retry(clip.as_deref())?.spawn()?;
            Ok(())
        },
    )
}

// The updater handoff already finished. Forward only the clip request,
// never a second --after-update behind the renderer flag.
fn software_retry(clip: Option<&str>) -> Result<std::process::Command> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command.arg("--software-rendering");
    if let Some(id) = clip {
        command.arg("--play").arg(id);
    }
    Ok(command)
}

fn launch_dashboard(
    accelerated: bool,
    ready: &std::cell::Cell<bool>,
    launch: impl FnOnce() -> Result<()>,
    retry_software: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if !accelerated {
        return launch();
    }
    // Slint may panic when no OpenGL configuration matches. Its backend is process-global.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(launch)) {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(error)) if ready.get() => return Err(error),
        Err(panic) if ready.get() => std::panic::resume_unwind(panic),
        _ => {}
    }
    retry_software()
}

fn backend(accelerated: bool) -> slint::BackendSelector {
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name(if accelerated { "femtovg" } else { "software" }.into())
}

fn create_dashboard(accelerated: bool) -> Result<Dashboard> {
    backend(accelerated).select()?;
    let ui = Dashboard::new()?;
    crate::platform::configure(&ui);
    Ok(ui)
}

fn run_window(
    marker: frame::InstanceMarker,
    clip: Option<String>,
    client: client::Client,
    accelerated: bool,
    ready: Rc<std::cell::Cell<bool>>,
) -> Result<()> {
    let ui = create_dashboard(accelerated)?;
    ui.global::<crate::Store>()
        .set_software_fallback(!accelerated && client.acceleration != Some(false));
    crate::diagnostics::attach(&ui);
    let app = attach(&ui, clip, client)?;
    let mut instance = None;
    let mut marker = Some(marker);
    let weak = ui.as_weak();
    use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
    let closing = app.clone();
    let mut resize = resize::Resize::default();
    ui.window().on_winit_window_event(move |window, event| {
        let Some(ui) = weak.upgrade() else {
            return EventResult::Propagate;
        };
        if matches!(
            event,
            WindowEvent::Focused(false) | WindowEvent::Occluded(true)
        ) && !ui.global::<crate::Store>().get_preview_id().is_empty()
            && let Ok(mut state) = app.try_borrow_mut()
        {
            state.stop_preview(&ui);
        }
        if window.has_winit_window()
            && let Some(marker) = marker.take()
        {
            ready.set(true);
            #[cfg(target_os = "linux")]
            {
                app.borrow_mut().drag = crate::platform::drag::Drag::attach(&ui);
            }
            match frame::InstanceWindow::attach(&ui, marker) {
                Ok(window) => instance = Some(window),
                Err(error) => message(&ui, error.to_string()),
            }
        }
        #[cfg(target_os = "linux")]
        if let Ok(mut app) = app.try_borrow_mut()
            && let Some(drag) = &mut app.drag
            && drag.handle(event)
        {
            return EventResult::PreventDefault;
        }
        #[cfg(target_os = "linux")]
        if let Some(frame) = instance.as_mut()
            && frame.handle(&ui, event)
        {
            return EventResult::PreventDefault;
        }
        if resize.defer(&ui, event) {
            return EventResult::PreventDefault;
        }
        let _keep_alive = &instance;
        EventResult::Propagate
    });
    let result = ui.run();
    closing.borrow_mut().shutdown(&ui);
    result?;
    Ok(())
}

fn attach(
    ui: &Dashboard,
    clip: Option<String>,
    client: client::Client,
) -> Result<Rc<RefCell<App>>> {
    client
        .attach
        .send(ui.as_weak())
        .map_err(|_| anyhow::anyhow!("Recorder worker stopped"))?;
    let app = bind_dashboard(ui, clip, client.jobs, client.updates);
    app.borrow_mut().client_thread = Some(client.worker);
    app.borrow().connect(ui);
    Ok(app)
}

fn bind_dashboard(
    ui: &Dashboard,
    pending_clip: Option<String>,
    jobs: SyncSender<Job>,
    updates: Receiver<Update>,
) -> Rc<RefCell<App>> {
    let installation = Installation::new(clipp_protocol::installed_directory().ok());
    let update = installation.update_status(UpdateStatus::default());
    ui.set_update(updates::update_view(&update));
    let app = Rc::new(RefCell::new(App {
        jobs,
        updates,
        client_thread: None,
        closing: false,
        settings: None,
        settings_choices: Default::default(),
        submitted_settings: None,
        pending_settings: 0,
        installation,
        update,
        checked_on_launch: false,
        last_event: String::new(),
        browse: Browse::default(),
        browse_token: 0,
        page: Page::default(),
        thumbnails: Default::default(),
        #[cfg(target_os = "linux")]
        drag: None,
        details: Default::default(),
        pending_trash: Default::default(),
        pending_favorites: Default::default(),
        sources: Sources::default(),
        sources_checked: None,
        preset_microphone: Default::default(),
        preset_system_audio: Default::default(),
        presets: Vec::new(),
        preset_editor: None,
        pending_presets: Default::default(),
        preset_name_drafts: Default::default(),
        history: History::new(),
        pending_clip,
        next_detail: 0,
        requested_clip: None,
        selected: None,
        editor: None,
        render: Default::default(),
        player: None,
        editor_retry: Default::default(),
        last_audible_volume: 100,
        audible_preview: None,
        media: None,
        player_timer: Timer::default(),
        preview: None,
        preview_timer: Timer::default(),
        preview_leave: Timer::default(),
        search_timer: Timer::default(),
        mic_timer: Timer::default(),
        meter: None,
    }));

    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    events::attach(ui, &app);
    app
}

impl App {
    fn shutdown(&mut self, ui: &Dashboard) {
        // The event loop no longer advances the microphone timeout. Drop the
        // meter before waiting on IPC so a late permission grant cannot start it.
        self.stop_mic_test(ui);
        // Closing immediately after an edit must still let the recorder acknowledge it.
        self.updates = std::sync::mpsc::channel().1;
        if let Some(worker) = self.client_thread.take() {
            worker.stop(&self.jobs);
        }
    }

    fn connect(&self, ui: &Dashboard) {
        if self.send(ui, Job::Connect) {
            ui.set_connecting(true);
            message(ui, "");
        }
    }

    fn send(&self, ui: &Dashboard, job: Job) -> bool {
        match self.jobs.try_send(job) {
            Ok(()) => return true,
            Err(TrySendError::Full(_)) => message(ui, "Recorder busy. Try again in a moment."),
            Err(TrySendError::Disconnected(_)) => message(ui, "The recorder connection closed"),
        }
        false
    }

    fn request(&self, ui: &Dashboard, command: Command) {
        self.send(ui, Job::Request(command));
    }
}

pub(crate) fn message(ui: &Dashboard, text: impl Into<SharedString>) {
    // Count posts synchronously. A reconnect can clear and restore the same
    // text before Slint delivers a property change notification.
    ui.set_message_revision(ui.get_message_revision().wrapping_add(1));
    ui.set_message(text.into());
}

#[test]
fn dashboard_exit_cancels_the_microphone_test_without_another_timer_tick() -> Result<()> {
    use std::{sync::mpsc, time::Duration};
    let ui = crate::test_dashboard()?;
    let app = bind_dashboard(&ui, None, mpsc::sync_channel(1).0, mpsc::channel().1);
    let store = ui.global::<crate::Store>();
    store.set_testing_mic(true);
    store.set_meter_level(50);
    let mut app = app.borrow_mut();
    app.mic_timer
        .start(slint::TimerMode::Repeated, Duration::from_secs(5), || {});
    assert!(app.mic_timer.running());
    app.shutdown(&ui);
    assert!(!app.mic_timer.running());
    assert!(!store.get_testing_mic());
    assert_eq!(store.get_meter_level(), 0);
    Ok(())
}

#[test]
fn renderer_retry_forwards_only_the_validated_clip() -> Result<()> {
    assert!(
        software_retry(None)?
            .get_args()
            .eq(["--software-rendering"])
    );
    assert!(software_retry(Some("game #2"))?.get_args().eq([
        "--software-rendering",
        "--play",
        "game #2"
    ]));
    Ok(())
}

#[test]
fn only_accelerated_startup_failures_retry_in_software() {
    let ready = std::cell::Cell::new(false);
    let fail = || anyhow::bail!("renderer failed");
    let retry = || Ok(());
    assert!(launch_dashboard(false, &ready, fail, retry).is_err());
    assert!(launch_dashboard(true, &ready, fail, retry).is_ok());
    assert!(launch_dashboard(true, &ready, || panic!("no GL config"), retry).is_ok());
    assert!(launch_dashboard(true, &ready, || Ok(()), fail).is_ok());
    ready.set(true);
    assert!(launch_dashboard(true, &ready, fail, retry).is_err());
}
