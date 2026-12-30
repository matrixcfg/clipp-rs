mod audio;
pub(in crate::capture) use audio::Game;
pub(crate) mod display;
mod encoding;
mod frame;
mod input;
mod pipewire;
mod pixels;
mod portal;
pub(crate) mod screenshot;
mod target;
pub(super) mod x11;

use anyhow::{Result, ensure};
use clipp_protocol::{Settings, Sources};
use std::{path::Path, sync::Arc};

pub(crate) use super::unix::available_space;
pub(super) use super::unix::{Encoder, source_failure};
pub(super) use encoding::{candidates, command};
pub(super) use input::Input;
pub(crate) use target::{Binding, GameFinder, Selector, WindowOffers};

pub(crate) fn replay_policy() -> super::ReplayPolicy {
    super::ReplayPolicy {
        pause_on_source_loss: true,
        requires_grant: crate::linux::wayland(),
        retain_input_selection: false,
    }
}

pub(crate) fn can_resume_auto_game(selection: Option<&Binding>) -> bool {
    // Wayland uses portal grants and never selects an X11 game.
    crate::linux::wayland() || target::game_ended(selection, x11::current_ticket)
}

pub(super) fn sources(
    offers: &WindowOffers,
    _selected: Option<&Binding>,
    root: &Path,
    settings: &Settings,
) -> Result<Sources> {
    let targets = target::targets(offers, root, settings)?;
    let (desktop_audio, microphones, audio_applications) = audio::choices();
    Ok(Sources {
        targets,
        desktop_audio,
        microphones,
        audio_applications,
    })
}

// Keep source selection fixed across hardware and software encoder attempts.
pub(super) struct Prepared {
    pub(super) video: Arc<Input>,
    pub(in crate::capture) audio: audio::Inputs,
}

pub(super) fn prepare(
    _tools: &Path,
    selector: Selector,
    settings: &Settings,
    _selected: Option<&Binding>,
) -> Result<Prepared> {
    ensure!(
        !settings.encoding.unwrap_or_default().format.hdr(),
        "Choose an SDR format for Linux capture"
    );
    let audio = audio::prepare(settings)?;
    let cursor = settings
        .recording_options
        .unwrap_or_default()
        .capture_cursor;
    let video = Arc::new(input::Input::open(selector, cursor)?);
    Ok(Prepared { video, audio })
}

pub(super) fn backend(selector: Selector) -> &'static str {
    match selector {
        Selector::Display(_) => "x11",
        Selector::Window(_) => "xcomposite",
        Selector::PortalMonitor | Selector::PortalWindow => "pipewire",
    }
}
