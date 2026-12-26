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
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    thread,
    time::Duration,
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

fn now() -> i64 {
    // SAFETY: reads the CoreMedia host clock without borrowing any Rust data.
    unsafe { clipp_audio_clock() }
}

const RATE: i64 = 48_000;
const FRAMES: usize = 480;
const JITTER: i64 = RATE / 20;

#[derive(Default)]
pub(super) struct Clock {
    epoch: AtomicI64,
    end: AtomicI64,
}

impl Clock {
    pub(super) fn reset(&self) {
        self.epoch.store(0, Ordering::Relaxed);
        self.end.store(0, Ordering::Relaxed);
    }

    pub(super) fn start(&self) {
        self.epoch.store(now(), Ordering::Release);
    }

    fn next(&self, offset: i64, stopping: bool, time: i64) -> Batch {
        let epoch = self.epoch.load(Ordering::Acquire);
        let end = self.end.load(Ordering::Acquire);
        if stopping && (end == 0 || epoch == 0) {
            return Batch::Done;
        }
        if epoch == 0 {
            return Batch::Wait(Duration::from_millis(2));
        }
        let start = epoch + offset;
        let count = if end == 0 {
            FRAMES
        } else {
            (end - start).clamp(0, FRAMES as i64) as usize
        };
        if count == 0 {
            return Batch::Done;
        }
        if time - start >= RATE / 2 {
            // The ring has already wrapped. Never fabricate a long silent
            // interval or try to drain hours of frames after a sleep/wake.
            return Batch::Expired;
        }
        // The small delivery delay accommodates asynchronously arriving
        // packets. Both audio tracks still begin at video time zero.
        let delay = start + count as i64 + JITTER - time;
        if delay > 0 {
            Batch::Wait(Duration::from_secs_f64(delay as f64 / RATE as f64))
        } else {
            Batch::Read { start, count }
        }
    }
}

#[derive(Debug, PartialEq)]
enum Batch {
    Wait(Duration),
    Read { start: i64, count: usize },
    Expired,
    Done,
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
    pub(in crate::capture) fn finish_audio(&self) {
        self.clock.end.store(now(), Ordering::Release);
    }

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
    audio::configure(cmd, settings, output, microphone, |cmd, name, source| {
        let input = Arc::clone(source);
        Track::attach(cmd, name, "f32le", move |mut writer, stopping| {
            let mut offset = 0;
            loop {
                let (start, count) =
                    match input
                        .clock
                        .next(offset, stopping.load(Ordering::Relaxed), now())
                    {
                        Batch::Done => return Ok(()),
                        Batch::Expired => anyhow::bail!("Audio input fell behind the video clock"),
                        Batch::Wait(delay) => {
                            thread::sleep(delay);
                            continue;
                        }
                        Batch::Read { start, count } => (start, count),
                    };
                let mut stereo = [0f32; FRAMES * 2];
                // SAFETY: Input's Arc keeps the native mixer alive. It fills
                // at most FRAMES stereo samples during this call.
                unsafe {
                    clipp_audio_mix(
                        input.context(),
                        name == "mic",
                        start,
                        stereo.as_mut_ptr(),
                        count,
                    )
                };
                // SAFETY: both macOS targets are little-endian. All bytes of
                // the initialized f32 samples are valid for the duration of write_all.
                let bytes = unsafe {
                    std::slice::from_raw_parts(stereo.as_ptr().cast(), size_of_val(&stereo))
                };
                writer.write_all(&bytes[..count * 2 * size_of::<f32>()])?;
                offset += count as i64;
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffered_audio_uses_first_video_time_and_drains_exactly_to_stop() {
        let clock = Clock::default();
        assert!(matches!(clock.next(0, false, 1000), Batch::Wait(_)));
        assert_eq!(clock.next(0, true, 1000), Batch::Done);
        clock.epoch.store(12_000, Ordering::Relaxed);
        assert_eq!(clock.next(0, false, 36_000), Batch::Expired);
        assert_eq!(
            clock.next(0, false, 12_000),
            Batch::Wait(Duration::from_millis(60))
        );
        assert_eq!(
            clock.next(0, false, 14_880),
            Batch::Read {
                start: 12_000,
                count: 480
            }
        );
        clock.end.store(12_683, Ordering::Relaxed);
        for stopping in [false, true] {
            assert_eq!(
                clock.next(480, stopping, 16_000),
                Batch::Read {
                    start: 12_480,
                    count: 203
                }
            );
            assert_eq!(clock.next(683, stopping, 16_000), Batch::Done);
        }
        clock.reset();
        assert!(matches!(clock.next(0, false, 16_000), Batch::Wait(_)));
    }
}
