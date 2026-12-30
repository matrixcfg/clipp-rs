mod audio;
mod encoding;
mod input;
pub(crate) mod screenshot;
mod target;
#[cfg(test)]
mod tests;

use anyhow::{Result, ensure};
use clipp_protocol::{Settings, Sources};
use std::{path::Path, sync::Arc};

pub(crate) use super::unix::available_space;
pub(super) use super::unix::{Encoder, source_failure};
pub(super) use encoding::{candidates, command};
pub(super) use input::Input;
pub(super) use target::Window;
pub(crate) use target::{Binding, GameFinder, Selector, WindowOffers};

pub(crate) fn replay_policy() -> super::ReplayPolicy {
    super::ReplayPolicy {
        pause_on_source_loss: true,
        requires_grant: true,
        retain_input_selection: true,
    }
}

pub(crate) fn can_resume_auto_game(selection: Option<&Binding>) -> bool {
    selection.is_some_and(Binding::game_ended)
}

pub(super) fn sources(
    offers: &WindowOffers,
    _selected: Option<&Binding>,
    root: &Path,
    settings: &Settings,
) -> Result<Sources> {
    let targets = target::targets(offers, root, settings)?;
    let (desktop_audio, microphones, audio_applications) = audio::choices()?;
    Ok(Sources {
        targets,
        desktop_audio,
        microphones,
        audio_applications,
    })
}

pub(super) struct Prepared {
    pub(super) video: Arc<Input>,
}

pub(super) fn prepare(
    _tools: &Path,
    selector: Selector,
    settings: &Settings,
    selected: Option<&Binding>,
) -> Result<Prepared> {
    ensure!(
        !settings.encoding.unwrap_or_default().format.hdr() || cfg!(target_arch = "aarch64"),
        "ScreenCaptureKit HDR capture requires Apple silicon"
    );
    #[cfg(test)]
    if selector == Selector::Fixture {
        return Ok(Prepared {
            video: Arc::new(Input::fixture(settings)?),
        });
    }
    let game = if settings.target == clipp_protocol::AUTO_GAME {
        Some(selector.confirmed_game(selected, selector.executable().as_deref())?)
    } else {
        None
    };
    Ok(Prepared {
        video: Arc::new(Input::open(selector, settings, game)?),
    })
}

// This entry point exists only in the Rust test executable. The packaged
// engine cannot resolve the fixture's missing display UUID.
#[test]
#[ignore = "started with an isolated home and stopped by scripts/qa/macos.py"]
fn record_generated_frames() -> Result<()> {
    ensure!(
        clipp_protocol::scope()?.starts_with("recording-test-"),
        "Missing isolated recorder scope"
    );
    crate::runtime::run()
}

pub(super) fn backend(_selector: Selector) -> &'static str {
    "screencapturekit"
}
