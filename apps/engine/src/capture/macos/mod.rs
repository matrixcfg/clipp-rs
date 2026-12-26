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
pub(crate) use target::{Binding, GameFinder, Selector, WindowOffers};

pub(crate) fn replay_policy() -> super::ReplayPolicy {
    super::ReplayPolicy {
        pause_on_source_loss: true,
        requires_grant: true,
    }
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

pub(super) fn prepare(_tools: &Path, selector: Selector, settings: &Settings) -> Result<Prepared> {
    ensure!(
        !settings.encoding.unwrap_or_default().format.hdr() || cfg!(target_arch = "aarch64"),
        "ScreenCaptureKit HDR capture requires Apple silicon"
    );
    Ok(Prepared {
        video: Arc::new(Input::open(selector, settings)?),
    })
}

pub(super) fn backend(_selector: Selector) -> &'static str {
    "screencapturekit"
}
