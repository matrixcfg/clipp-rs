pub(crate) use super::instance::{
    InstanceMarker, acquire_instance, instance_marker, wait_for_exit,
};
use super::{instance, shortcuts};
use crate::{Dashboard, Store, app::message};
use anyhow::Result;
use slint::{
    ComponentHandle, Timer,
    winit_030::{
        WinitWindowAccessor,
        winit::{
            event::{ElementState, MouseButton, WindowEvent},
            keyboard::ModifiersState,
            window::{CursorIcon, ResizeDirection},
        },
    },
};
use std::{
    cell::Cell,
    process::{Command, Stdio},
    rc::Rc,
    sync::Arc,
    thread,
};

pub fn set_theme(ui: &Dashboard, choice: clipp_protocol::AppTheme) {
    ui.global::<crate::Theme>().set_selected(choice as i32);
}

pub fn leave_player_fullscreen(ui: &Dashboard) {
    if ui.global::<Store>().get_player_fullscreen() {
        ui.global::<Store>().invoke_toggle_fullscreen();
    }
}

pub struct InstanceWindow {
    _listener: Timer,
    modifiers: ModifiersState,
    edge: Option<ResizeDirection>,
}

const LINK_ERROR: &str = "Could not open link.";

fn run_opener(
    mut command: Command,
    failed: impl FnOnce() + Send + 'static,
) -> std::io::Result<thread::JoinHandle<()>> {
    thread::Builder::new().spawn(move || {
        let result = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !result.is_ok_and(|status| status.success()) {
            failed();
        }
    })
}

fn link_failure_handler(
    ui: &Dashboard,
    latest: &Cell<Arc<()>>,
) -> impl FnOnce(Dashboard) + Send + 'static {
    // An opener can outlive a later click or a newer recorder notice.
    let request = Arc::new(());
    let current = Arc::downgrade(&request);
    latest.set(request);
    let revision = ui.get_message_revision();
    move |ui| {
        if current.upgrade().is_some()
            && ui.window().is_visible()
            && (ui.get_message().is_empty() || ui.get_message_revision() == revision)
        {
            message(&ui, LINK_ERROR);
        }
    }
}

fn open(ui: &Dashboard, latest: &Cell<Arc<()>>, url: &str) {
    let opener = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else {
        "xdg-open"
    };
    let mut command = Command::new(opener);
    command.arg(url);
    let weak = ui.as_weak();
    let report = link_failure_handler(ui, latest);
    if run_opener(command, move || {
        let _ = weak.upgrade_in_event_loop(report);
    })
    .is_err()
    {
        message(ui, LINK_ERROR);
    }
}

impl InstanceWindow {
    pub fn attach(ui: &Dashboard, marker: InstanceMarker) -> Result<Self> {
        let weak = ui.as_weak();
        ui.on_window_minimize(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().set_minimized(true);
            }
        });
        let weak = ui.as_weak();
        ui.on_window_toggle_maximize(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().set_maximized(!ui.window().is_maximized());
            }
        });
        let weak = ui.as_weak();
        ui.on_window_close(move || {
            if let Some(ui) = weak.upgrade() {
                let _ = ui
                    .window()
                    .dispatch_event_with_result(slint::platform::WindowEvent::CloseRequested);
            }
        });
        let weak = ui.as_weak();
        ui.on_window_drag(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().with_winit_window(|w| {
                    let _ = w.drag_window();
                });
            }
        });
        let weak = ui.as_weak();
        ui.global::<Store>().on_toggle_fullscreen(move || {
            if let Some(ui) = weak.upgrade() {
                let store = ui.global::<Store>();
                let fullscreen = !store.get_player_fullscreen() && ui.get_player_open();
                ui.window().set_fullscreen(fullscreen);
                store.set_player_fullscreen(fullscreen);
            }
        });
        let latest = Rc::new(Cell::default());
        let link = |url: &'static str| {
            let weak = ui.as_weak();
            let latest = latest.clone();
            move || {
                if let Some(ui) = weak.upgrade() {
                    open(&ui, &latest, url);
                }
            }
        };
        ui.on_open_discord(link("https://discord.gg/fX5yC8CduV"));
        ui.on_open_repository(link(env!("CARGO_PKG_REPOSITORY")));
        ui.on_release_notes(link(concat!(env!("CARGO_PKG_REPOSITORY"), "/releases")));
        ui.on_open_notices(link(concat!(
            env!("CARGO_PKG_REPOSITORY"),
            "/blob/main/NOTICE.md"
        )));
        shortcuts::attach(ui);
        Ok(Self {
            _listener: instance::listen(ui, &marker)?,
            modifiers: ModifiersState::empty(),
            edge: None,
        })
    }

    pub fn handle(&mut self, ui: &Dashboard, event: &WindowEvent) -> bool {
        if shortcuts::handle(ui, event, &mut self.modifiers) {
            return true;
        }
        let window = ui.window();
        if matches!(event, WindowEvent::Resized(_)) {
            ui.set_window_is_maximized(window.is_maximized());
        }
        if window.is_maximized() || window.is_fullscreen() || !ui.get_integrated_frame() {
            self.edge = None;
            return false;
        }
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                let size = window.size();
                let border = f64::from(window.scale_factor()) * 5.;
                let edge = |coord: f64, size: u32| {
                    if coord <= border {
                        -1
                    } else if coord >= f64::from(size) - border {
                        1
                    } else {
                        0
                    }
                };
                use ResizeDirection::*;
                self.edge = match (edge(position.x, size.width), edge(position.y, size.height)) {
                    (-1, -1) => Some(NorthWest),
                    (0, -1) => Some(North),
                    (1, -1) => Some(NorthEast),
                    (-1, 0) => Some(West),
                    (1, 0) => Some(East),
                    (-1, 1) => Some(SouthWest),
                    (0, 1) => Some(South),
                    (1, 1) => Some(SouthEast),
                    _ => None,
                };
                window.with_winit_window(|w| {
                    w.set_cursor(self.edge.map(CursorIcon::from).unwrap_or_default())
                });
            }
            WindowEvent::CursorLeft { .. } => self.edge = None,
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                if let Some(edge) = self.edge {
                    return window
                        .with_winit_window(|w| w.drag_resize_window(edge).is_ok())
                        .unwrap_or_default();
                }
            }
            _ => {}
        }
        false
    }
}

#[test]
fn opener_reports_failed_exits_and_spawn_errors_off_thread() -> Result<()> {
    for (program, fails) in [("true", false), ("false", true), ("", true)] {
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = run_opener(Command::new(program), move || {
            tx.send(thread::current().id()).unwrap();
        })?;
        let worker_id = worker.thread().id();
        worker.join().unwrap();
        assert_eq!(rx.try_recv().ok(), fails.then_some(worker_id), "{program}");
    }
    Ok(())
}

#[test]
fn late_link_failures_respect_newer_actions_and_window_close() -> Result<()> {
    let ui = crate::test_dashboard()?;
    ui.show()?;
    let latest = Cell::default();
    let first = link_failure_handler(&ui, &latest);
    let second = link_failure_handler(&ui, &latest);
    first(ui.clone_strong());
    assert!(ui.get_message().is_empty());
    second(ui.clone_strong());
    assert_eq!(ui.get_message(), LINK_ERROR);

    let before_notice = link_failure_handler(&ui, &latest);
    message(&ui, "Save failed");
    before_notice(ui.clone_strong());
    assert_eq!(ui.get_message(), "Save failed");

    let before_close = link_failure_handler(&ui, &latest);
    ui.hide()?;
    before_close(ui.clone_strong());
    assert_eq!(ui.get_message(), "Save failed");
    Ok(())
}

#[test]
fn link_failure_preserves_a_reposted_recorder_error() -> Result<()> {
    let ui = crate::test_dashboard()?;
    ui.show()?;
    let latest = Cell::default();
    message(&ui, "Recorder offline");
    let delayed = link_failure_handler(&ui, &latest);
    message(&ui, "");
    message(&ui, "Recorder offline");
    delayed(ui.clone_strong());
    assert_eq!(ui.get_message(), "Recorder offline");

    let unchanged = link_failure_handler(&ui, &latest);
    unchanged(ui.clone_strong());
    assert_eq!(ui.get_message(), LINK_ERROR);
    Ok(())
}
