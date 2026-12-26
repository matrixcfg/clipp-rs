//! Clock microphone and application tracks from the same host time. Fill
//! silent periods explicitly so a quiet app cannot stall the FFmpeg muxer.
use super::{Encoder, Input};
use crate::capture::unix::audio::{self, Track};
use anyhow::{Result, ensure};
use clipp_protocol::{Choice, Settings};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    io::Write,
    path::PathBuf,
    process::Command,
    sync::{Arc, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};

unsafe extern "C" {
    fn clipp_audio_choices() -> *mut c_char;
    fn clipp_audio_game(context: *mut c_void, path: *const c_char);
    fn clipp_audio_clock() -> i64;
    fn clipp_audio_mix(context: *mut c_void, mic: bool, start: i64, data: *mut f32, frames: usize);
}

#[unsafe(no_mangle)]
extern "C" fn clipp_record_talk_pressed(key: u16) -> bool {
    crate::tray::talk_pressed(key)
}

pub(super) fn choices() -> Result<(Vec<Choice>, Vec<Choice>, Vec<Choice>)> {
    // SAFETY: native code returns a new NUL-terminated JSON allocation.
    let bytes = unsafe { clipp_audio_choices() };
    ensure!(!bytes.is_null(), "Could not list audio devices");
    let result = unsafe {
        serde_json::from_slice::<(Vec<Choice>, Vec<Choice>)>(CStr::from_ptr(bytes).to_bytes())
    };
    unsafe { libc::free(bytes.cast()) };
    let (devices, mut apps) = result?;
    apps.sort_by(|a, b| a.id.cmp(&b.id));
    apps.dedup_by(|a, b| a.id == b.id);
    apps.sort_by_cached_key(|app| app.label.to_lowercase());
    let choice = |id: &str, label: &str| Choice {
        id: id.into(),
        label: label.into(),
    };
    let desktop = vec![
        choice("", "Off"),
        choice("default", "System audio"),
        choice(clipp_protocol::APPLICATION_AUDIO, "Selected applications"),
    ];
    let mut mics = vec![choice("", "Off"), choice("default", "Default microphone")];
    mics.extend(devices);
    Ok((desktop, mics, apps))
}

impl Input {
    fn set_game(&self, game: Option<PathBuf>) {
        let path = game
            .as_ref()
            .and_then(|p| CString::new(p.as_os_str().as_encoded_bytes()).ok());
        // SAFETY: the native side copies the path before dispatching its update.
        unsafe {
            clipp_audio_game(
                self.context(),
                path.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
            )
        }
    }
}

impl Encoder {
    pub(in crate::capture) fn set_audio_game(&self, game: Option<PathBuf>) {
        self.input.set_game(game);
    }
}

pub(super) fn configure(
    cmd: &mut Command,
    input: &Arc<Input>,
    settings: &Settings,
    game: Option<PathBuf>,
) -> Result<Vec<Track>> {
    input.set_game(game);
    let output = (!settings.desktop_audio.is_empty()).then_some(input);
    let microphone = (!settings.microphone.is_empty()).then_some(input);
    let origin = Instant::now();
    // SAFETY: reads the CoreMedia host clock without borrowing any Rust data.
    let epoch = unsafe { clipp_audio_clock() };
    audio::configure(cmd, settings, output, microphone, |cmd, name, source| {
        let input = Arc::clone(source);
        Track::attach(cmd, name, "f32le", move |mut writer, stopping| {
            const FRAMES: usize = 480;
            let mut start = epoch;
            // Deliver the first 10 ms after a short jitter buffer. Audio
            // timestamps still start at zero relative to video.
            let mut deadline = origin + Duration::from_millis(60);
            while !stopping.load(Ordering::Relaxed) {
                thread::sleep(deadline.saturating_duration_since(Instant::now()));
                let mut stereo = [0f32; FRAMES * 2];
                // SAFETY: Input's Arc keeps the native mixer alive. It fills
                // at most FRAMES stereo samples during this call.
                unsafe {
                    clipp_audio_mix(
                        input.context(),
                        name == "mic",
                        start,
                        stereo.as_mut_ptr(),
                        FRAMES,
                    )
                };
                // SAFETY: both macOS targets are little-endian. All bytes of
                // the initialized f32 samples are valid for the duration of write_all.
                let bytes = unsafe {
                    std::slice::from_raw_parts(stereo.as_ptr().cast(), size_of_val(&stereo))
                };
                writer.write_all(bytes)?;
                start += FRAMES as i64;
                deadline += Duration::from_millis(10);
            }
            Ok(())
        })
    })
}
