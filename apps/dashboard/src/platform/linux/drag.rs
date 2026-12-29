mod wayland;
mod x11;

use crate::{Dashboard, app::message};
use anyhow::Result;
use slint::{
    ComponentHandle,
    winit_030::winit::{
        event::{ElementState, MouseButton, WindowEvent},
        keyboard::{Key, NamedKey},
        raw_window_handle::{HasWindowHandle, RawWindowHandle},
    },
};
use std::{path::Path, sync::mpsc};

pub(crate) enum Drag {
    Wayland(wayland::Source),
    X11(Option<mpsc::Sender<()>>),
}

impl Drag {
    pub fn attach(ui: &Dashboard) -> Option<Self> {
        let handle = ui.window().window_handle();
        match handle.window_handle().ok()?.as_raw() {
            RawWindowHandle::Wayland(surface) => {
                wayland::Source::new(ui, surface).ok().map(Self::Wayland)
            }
            RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_) => Some(Self::X11(None)),
            _ => None,
        }
    }

    pub fn start(&mut self, ui: &Dashboard, path: &Path) -> Result<()> {
        let uri = format!("{}\r\n", gst::glib::filename_to_uri(path, None)?);
        match self {
            Self::Wayland(source) => source.start(ui, uri)?,
            Self::X11(release) => {
                let (tx, rx) = mpsc::channel();
                let weak = ui.as_weak();
                std::thread::Builder::new().spawn(move || {
                    if x11::drag(&uri, rx).is_err() {
                        let _ = weak.upgrade_in_event_loop(|ui| {
                            message(&ui, "Couldn’t drag the file. Try again.")
                        });
                    }
                })?;
                *release = Some(tx);
            }
        }
        Ok(())
    }

    pub fn handle(&mut self, event: &WindowEvent) -> bool {
        match self {
            Self::Wayland(source) => source.dispatch(),
            Self::X11(release) if release.is_some() => match event {
                WindowEvent::MouseInput {
                    button: MouseButton::Left,
                    state: ElementState::Released,
                    ..
                } => {
                    let _ = release.take().unwrap().send(());
                }
                WindowEvent::KeyboardInput { event, .. }
                    if event.logical_key == Key::Named(NamedKey::Escape) =>
                {
                    *release = None;
                    return true;
                }
                WindowEvent::Focused(false) => *release = None,
                _ => {}
            },
            _ => {}
        }
        false
    }
}
