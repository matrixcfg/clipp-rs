//! Retain one ScreenCaptureKit source through hardware and software attempts.
//! The framework owns the frame surfaces. Rust owns the recorder lifetime.
use super::Selector;
use crate::capture::unix::EncoderFailure;
use anyhow::{Context, Result, ensure};
use clipp_protocol::Settings;
use serde_json::json;
use std::{
    ffi::{CStr, CString, c_char, c_void},
    io,
    os::fd::AsRawFd,
    path::Path,
    process::ChildStdin,
    ptr::NonNull,
    sync::Mutex,
};

unsafe extern "C" {
    fn clipp_capture_open(
        source: u32,
        owner: i32,
        json: *const c_char,
        error: *mut c_char,
    ) -> *mut c_void;
    fn clipp_capture_close(context: *mut c_void);
    fn clipp_capture_encode(context: *mut c_void, hardware: bool, error: *mut c_char) -> bool;
    fn clipp_capture_start(context: *mut c_void) -> i64;
    fn clipp_capture_write(context: *mut c_void, fd: i32, error: *mut c_char) -> i32;
    #[cfg(test)]
    fn clipp_capture_fixture(json: *const c_char) -> *mut c_void;
}

pub(super) fn detail(error: &[c_char; 512]) -> String {
    // All native errors use strlcpy into this zero-initialized buffer.
    unsafe { CStr::from_ptr(error.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

pub(in crate::capture) struct Input {
    context: NonNull<c_void>,
    writer: Mutex<()>,
    pub(super) clock: super::audio::Clock,
    #[cfg(test)]
    pub(super) fixture_audio: Option<Box<super::audio::FixtureAudio>>,
}

// SAFETY: the retained Objective-C owner uses atomic snapshots and synchronized
// audio queues. Only one Rust thread may configure or use its video writer.
unsafe impl Send for Input {}
unsafe impl Sync for Input {}

impl Drop for Input {
    fn drop(&mut self) {
        // SAFETY: the final Arc owns the only retained reference passed to Rust.
        unsafe { clipp_capture_close(self.context.as_ptr()) }
    }
}

fn options(s: &Settings, game: Option<&Path>) -> Result<CString> {
    let prefs = s.preferences.as_ref();
    let encoding = s.encoding.unwrap_or_default();
    let apps = s.desktop_audio == clipp_protocol::APPLICATION_AUDIO;
    let game_volume = prefs.filter(|_| apps).and_then(|p| p.game_volume);
    ensure!(
        matches!(s.desktop_audio.as_str(), "" | "default") || apps,
        "Choose system audio, applications or Off"
    );
    let values = json!({
        "width": s.width, "height": s.height, "fps": s.fps, "bitrate": s.bitrate_kbps * 1000,
        "codec": encoding.format.codec(), "hdr": encoding.format.hdr(), "fast": encoding.performance,
        "hardware": super::encoding::candidates(s).contains(&"videotoolbox"),
        "cursor": s.recording_options.unwrap_or_default().capture_cursor,
        "system": s.desktop_audio == "default",
        "applications": prefs.filter(|_| apps).map(|p| &p.applications),
        "gameVolume": game_volume,
        "game": game_volume.and(game),
        "microphone": s.microphone,
        "talk": prefs.map_or(0, |p| p.talk_key),
    });
    Ok(CString::new(serde_json::to_vec(&values)?)?)
}

impl Input {
    fn new(context: *mut c_void, error: &[c_char; 512]) -> Result<Self> {
        Ok(Self {
            context: NonNull::new(context).with_context(|| detail(error))?,
            writer: Mutex::new(()),
            clock: Default::default(),
            #[cfg(test)]
            fixture_audio: None,
        })
    }

    pub(super) fn open(selector: Selector, s: &Settings, game: Option<&Path>) -> Result<Self> {
        let options = options(s, game)?;
        selector.before_capture()?;
        let (source, owner) = selector.native();
        let mut error = [0; 512];
        // SAFETY: the bridge copies its arguments before returning a retained source.
        let context =
            unsafe { clipp_capture_open(source, owner, options.as_ptr(), error.as_mut_ptr()) };
        let input = Self::new(context, &error)?;
        selector.check()?;
        Ok(input)
    }

    pub(super) fn context(&self) -> *mut c_void {
        self.context.as_ptr()
    }

    #[cfg(test)]
    pub(super) fn fixture(s: &Settings) -> Result<Self> {
        let json = options(s, None)?;
        // SAFETY: the fixture copies the options and returns an owned surface.
        let raw = unsafe { clipp_capture_fixture(json.as_ptr()) };
        ensure!(!raw.is_null(), "Could not allocate a synthetic surface");
        Self::new(raw, &[0; 512])
    }

    pub(super) fn encode(&self, hardware: bool) -> Result<()> {
        let _writer = self.writer.lock().unwrap();
        let mut error = [0; 512];
        // SAFETY: this exclusive writer guard prevents encoder replacement during a write.
        ensure!(
            unsafe { clipp_capture_encode(self.context(), hardware, error.as_mut_ptr()) },
            "{}",
            detail(&error)
        );
        self.clock.reset();
        Ok(())
    }

    pub(in crate::capture) fn start_clock(&self, compressed: bool) -> super::audio::VideoEpoch {
        let _writer = self.writer.lock().unwrap();
        // SAFETY: the guard gives us exclusive access to the configured writer.
        let origin = unsafe { clipp_capture_start(self.context()) };
        self.clock.start(origin, compressed)
    }

    pub(in crate::capture) fn write_frame(&self, pipe: &mut ChildStdin, first: bool) -> Result<()> {
        let _writer = self.writer.lock().unwrap();
        let mut error = [0; 512];
        if first {
            self.clock.first_write(super::audio::now);
        }
        // SAFETY: the descriptor is exclusively borrowed for this synchronous write.
        match unsafe { clipp_capture_write(self.context(), pipe.as_raw_fd(), error.as_mut_ptr()) } {
            0 => Ok(()),
            n if n > 0 => Err(io::Error::from_raw_os_error(n).into()),
            -2 => Err(anyhow::anyhow!(detail(&error)).context(EncoderFailure)),
            _ => anyhow::bail!("{}", detail(&error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipp_protocol::{APPLICATION_AUDIO, ApplicationAudio, Preferences};

    #[test]
    fn application_selection_can_never_open_the_system_mix() -> Result<()> {
        let mut settings = Settings {
            desktop_audio: APPLICATION_AUDIO.into(),
            ..Default::default()
        };
        let config = |s: &Settings| -> Result<serde_json::Value> {
            Ok(serde_json::from_slice(
                options(s, Some(Path::new("/Games/Pilot")))?.as_bytes(),
            )?)
        };
        assert_eq!(config(&settings)?["system"], false);
        settings.preferences = Some(Preferences {
            applications: vec![ApplicationAudio {
                executable: "/Applications/Synthetic.app/Contents/MacOS/Synthetic".into(),
                volume: 39,
            }],
            game_volume: Some(87),
            ..Default::default()
        });
        let selected = config(&settings)?;
        assert_eq!(selected["system"], false);
        assert_eq!(selected["applications"][0]["volume"], 39);
        assert_eq!(selected["gameVolume"], 87);
        assert_eq!(selected["game"], "/Games/Pilot");
        settings.desktop_audio.clear();
        let off = config(&settings)?;
        assert_eq!(off["system"], false);
        assert!(
            off["applications"].is_null() && off["gameVolume"].is_null() && off["game"].is_null()
        );
        settings.desktop_audio = "stale-device".into();
        assert!(options(&settings, None).is_err());
        Ok(())
    }
}
