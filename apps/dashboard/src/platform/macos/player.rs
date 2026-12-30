//! AVFoundation supplies playback timing and audio. Slint pulls only the
//! latest frame and owns its RGBA buffer. Hover previews use their own timer.
mod software;
use crate::platform::{PlaybackView, filmstrip::Info};
use anyhow::{Context, Result, ensure};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode};
use std::{
    cell::{Cell, RefCell},
    ffi::{CString, c_char, c_void},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::NonNull,
    rc::Rc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct PlayerTime {
    seconds: f64,
    duration: f64,
    audio: u32,
    seeking: bool,
    ended: bool,
}

unsafe extern "C" {
    fn clipp_context_create() -> *mut c_void;
    fn clipp_context_release(context: *mut c_void);
    fn clipp_player_open(file: *const c_char, muted: bool, volume: u8) -> *mut c_void;
    fn clipp_player_close(player: *mut c_void);
    fn clipp_player_time(player: *mut c_void, time: *mut PlayerTime) -> i32;
    fn clipp_player_error(player: *mut c_void, message: *mut u8, capacity: usize) -> usize;
    fn clipp_player_frame(
        player: *mut c_void,
        context: *mut c_void,
        width: u32,
        height: u32,
        allocate: extern "C" fn(*mut c_void, u32, u32) -> *mut u8,
        destination: *mut c_void,
    ) -> i32;
    fn clipp_player_seek(player: *mut c_void, seconds: f64);
    fn clipp_player_rate(player: *mut c_void, rate: f32);
    fn clipp_player_muted(player: *mut c_void, muted: bool);
    fn clipp_player_volume(player: *mut c_void, volume: u8);
    fn clipp_player_audio(player: *mut c_void, track: u32) -> bool;
    fn clipp_player_use_audio(player: *mut c_void, duration: f64, tracks: u32);
}

type Pixels = SharedPixelBuffer<Rgba8Pixel>;
type WindowSize = Box<dyn Fn() -> Option<slint::PhysicalSize>>;

extern "C" fn allocate(destination: *mut c_void, width: u32, height: u32) -> *mut u8 {
    if !(1..=4096).contains(&width) || !(1..=4096).contains(&height) {
        return std::ptr::null_mut();
    }
    // Called synchronously by clipp_player_frame while the caller owns the slot.
    unsafe { &mut *destination.cast::<Option<Pixels>>() }
        .insert(Pixels::new(width, height))
        .make_mut_bytes()
        .as_mut_ptr()
}

pub(crate) struct PlaybackRuntime(Rc<ContextRef>);
struct ContextRef(NonNull<c_void>);

impl Drop for ContextRef {
    fn drop(&mut self) {
        unsafe { clipp_context_release(self.0.as_ptr()) };
    }
}

pub(crate) struct Player {
    handle: NonNull<c_void>,
    path: PathBuf,
    software: RefCell<Option<software::Decoder>>,
    buffering: Cell<Option<Instant>>,
    context: Rc<ContextRef>,
    window_size: Option<WindowSize>,
    repaint: Timer,
    time: Cell<PlayerTime>,
    playing: Cell<bool>,
    rate: Cell<f32>,
    start_progress: f32,
    first_frame: Option<Instant>,
    silent_edit: bool,
}

impl Player {
    pub fn open(
        ui: &impl PlaybackView,
        path: &Path,
        media: &mut Option<PlaybackRuntime>,
        start_progress: Option<f32>,
        muted: bool,
        volume: u8,
    ) -> Result<Self> {
        let window = ui.as_weak();
        let size = Box::new(move || window.upgrade().map(|ui| ui.window().size()));
        let mut player = Self::load(Some(size), path, media, muted, volume)?;
        let weak = ui.as_weak();
        player
            .repaint
            .start(TimerMode::Repeated, Duration::from_millis(16), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.refresh();
                }
            });
        player.start_progress = start_progress.unwrap_or_default();
        Ok(player)
    }

    pub(in crate::platform) fn load(
        window_size: Option<WindowSize>,
        path: &Path,
        media: &mut Option<PlaybackRuntime>,
        muted: bool,
        volume: u8,
    ) -> Result<Self> {
        let filename = CString::new(path.as_os_str().as_bytes())?;
        let runtime = match media {
            Some(runtime) => runtime,
            None => {
                let context = NonNull::new(unsafe { clipp_context_create() })
                    .context("Could not start Core Image")?;
                media.insert(PlaybackRuntime(Rc::new(ContextRef(context))))
            }
        };
        let handle = NonNull::new(unsafe { clipp_player_open(filename.as_ptr(), muted, volume) })
            .context("Could not open this clip in AVFoundation")?;
        Ok(Self {
            handle,
            path: path.to_owned(),
            software: RefCell::default(),
            buffering: Cell::default(),
            context: runtime.0.clone(),
            window_size,
            repaint: Timer::default(),
            time: Cell::default(),
            playing: Cell::new(true),
            rate: Cell::new(1.),
            start_progress: 0.,
            first_frame: Some(Instant::now()),
            silent_edit: false,
        })
    }

    fn bounds(&self) -> (u32, u32) {
        match self.window_size.as_ref().and_then(|size| size()) {
            Some(size) => (size.width.clamp(1, 4096), size.height.clamp(1, 4096)),
            None => (640, 480),
        }
    }

    pub(in crate::platform) fn frame(&mut self) -> Result<Option<Image>> {
        ensure!(
            self.buffering
                .get()
                .is_none_or(|t| t.elapsed() < Duration::from_secs(12)),
            "Timed out waiting for software video playback"
        );
        if let Some(decoder) = self.software.get_mut()
            && decoder.preparing()
        {
            if let Some((duration, tracks)) = decoder.prepare()? {
                unsafe { clipp_player_use_audio(self.handle.as_ptr(), duration, tracks) };
            }
            return Ok(None);
        }
        let mut time = PlayerTime::default();
        let status = unsafe { clipp_player_time(self.handle.as_ptr(), &mut time) };
        if status < 0
            || self
                .first_frame
                .is_some_and(|t| time.ended || t.elapsed() > Duration::from_secs(5))
        {
            if self.software.get_mut().is_some() {
                let mut message = [0; 1024];
                // The bridge copies at most capacity bytes from the current native error.
                let len = unsafe {
                    clipp_player_error(self.handle.as_ptr(), message.as_mut_ptr(), message.len())
                };
                ensure!(len != 0, "Could not load the audio tracks");
                anyhow::bail!(
                    "Playback failed. {}",
                    String::from_utf8_lossy(&message[..len])
                );
            }
            unsafe { clipp_player_rate(self.handle.as_ptr(), 0.) };
            // Until the first picture, retry at the requested hover position.
            // A later failure resumes from the last displayed position.
            if self.first_frame.is_none() && self.duration() > 0. {
                self.start_progress = (self.position() / self.duration()) as f32;
            }
            self.time.set(PlayerTime::default());
            self.first_frame = None;
            self.buffering.set(Some(Instant::now()));
            let decoder = software::Decoder::start(&self.path, self.bounds())?;
            *self.software.get_mut() = Some(decoder);
            return Ok(None);
        }
        if status == 0 {
            return Ok(None);
        }
        let starting = self.duration() == 0.;
        self.time.set(time);
        if starting {
            if self.start_progress > 0. {
                self.seek(self.start_progress)?;
            }
            if self.playing() {
                self.resume();
            }
        }
        if self.time.get().seeking {
            return Ok(None);
        }
        if time.ended {
            self.playing.set(false);
            self.repaint.stop();
        }
        let (width, height) = self.bounds();
        if let Some(decoder) = self.software.get_mut() {
            let now = Instant::now();
            if decoder.resize((width, height), time.seconds, now)? {
                // Keep the existing picture and audio position until the
                // replacement decoder has a frame at the new resolution.
                unsafe { clipp_player_rate(self.handle.as_ptr(), 0.) };
                self.buffering.set(Some(now));
                return Ok(None);
            }
            let frame = decoder.frame(time.seconds)?;
            if frame.is_some() && self.buffering.take().is_some() && self.playing() {
                self.resume();
            }
            return Ok(frame.map(Image::from_rgba8));
        }
        let mut frame: Option<Pixels> = None;
        let result = unsafe {
            clipp_player_frame(
                self.handle.as_ptr(),
                self.context.0.as_ptr(),
                width,
                height,
                allocate,
                std::ptr::from_mut(&mut frame).cast(),
            )
        };
        ensure!(result >= 0, "Could not render the decoded video frame");
        if frame.is_some() {
            self.first_frame = None;
        }
        Ok(frame.map(Image::from_rgba8))
    }

    pub(in crate::platform) fn duration(&self) -> f64 {
        self.time.get().duration
    }

    pub fn position(&self) -> f64 {
        self.time.get().seconds
    }

    pub fn playing(&self) -> bool {
        self.playing.get()
    }

    pub fn seeking(&self) -> bool {
        self.time.get().seeking || self.buffering.get().is_some()
    }

    pub fn toggle(&self) -> Result<()> {
        if self.time.get().ended {
            self.play_from(0.)
        } else if self.playing() {
            self.pause()
        } else {
            self.resume();
            Ok(())
        }
    }

    pub fn pause(&self) -> Result<()> {
        unsafe { clipp_player_rate(self.handle.as_ptr(), 0.) };
        self.playing.set(false);
        self.repaint.stop();
        Ok(())
    }

    fn resume(&self) {
        self.playing.set(true);
        self.repaint.restart();
        if self.buffering.get().is_none() {
            unsafe { clipp_player_rate(self.handle.as_ptr(), self.rate.get()) };
        }
    }

    pub fn play_from(&self, seconds: f64) -> Result<()> {
        self.seek_seconds(seconds)?;
        self.resume();
        Ok(())
    }

    pub fn seek(&self, ratio: f32) -> Result<()> {
        self.seek_seconds(self.duration() * f64::from(ratio))
    }

    pub fn seek_seconds(&self, seconds: f64) -> Result<()> {
        ensure!(seconds.is_finite(), "Invalid seek position");
        let seconds = seconds.clamp(0., (self.duration() - 0.000_001).max(0.));
        if let Some(decoder) = self.software.borrow_mut().as_mut() {
            unsafe { clipp_player_rate(self.handle.as_ptr(), 0.) };
            decoder.seek(seconds)?;
            self.buffering.set(Some(Instant::now()));
        }
        self.time.set(PlayerTime {
            seconds,
            seeking: true,
            ended: false,
            ..self.time.get()
        });
        unsafe { clipp_player_seek(self.handle.as_ptr(), seconds) };
        Ok(())
    }

    pub fn cycle_speed(&self) -> Result<f32> {
        let rate = match self.rate.get() {
            1.0 => 0.75,
            0.75 => 0.5,
            0.5 => 0.25,
            0.25 => 2.0,
            2.0 => 1.5,
            _ => 1.0,
        };
        self.rate.set(rate);
        if self.playing() && self.buffering.get().is_none() {
            unsafe { clipp_player_rate(self.handle.as_ptr(), rate) };
        }
        Ok(rate)
    }

    pub(in crate::platform) fn has_audio(&self) -> bool {
        self.time.get().audio > 0
    }

    pub fn set_muted(&self, muted: bool) -> Result<()> {
        unsafe { clipp_player_muted(self.handle.as_ptr(), muted || self.silent_edit) };
        Ok(())
    }

    pub fn set_volume(&self, volume: u8) -> Result<()> {
        unsafe { clipp_player_volume(self.handle.as_ptr(), volume.min(100)) };
        Ok(())
    }

    pub fn select_audio(&mut self, info: &Info, selected: usize, muted: bool) -> Result<()> {
        self.silent_edit = selected >= info.audio.len();
        if !self.silent_edit {
            ensure!(
                self.time.get().audio as usize == info.audio.len()
                    && unsafe { clipp_player_audio(self.handle.as_ptr(), selected as u32) },
                "The selected audio track is unavailable"
            );
        }
        self.set_muted(muted)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.repaint.stop();
        unsafe { clipp_player_close(self.handle.as_ptr()) };
    }
}
