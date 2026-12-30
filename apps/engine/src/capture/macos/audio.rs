//! Clock microphone and application tracks from the same host time. Fill
//! silent periods explicitly so a quiet app cannot stall the FFmpeg muxer.
use super::{Encoder, Input};
use crate::capture::unix::{
    EncoderFailure,
    audio::{self, Track},
};
use anyhow::{Result, ensure};
use clipp_protocol::{Choice, Settings};
use std::{
    collections::VecDeque,
    ffi::{CStr, CString, c_char, c_void},
    io::{self, Write},
    path::PathBuf,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

unsafe extern "C" {
    fn clipp_capture_now() -> i64;
    fn clipp_audio_choices() -> *mut c_char;
    fn clipp_audio_game(context: *mut c_void, path: *const c_char);
    fn clipp_audio_clock() -> i64;
    fn clipp_audio_mix(
        context: *mut c_void,
        mic: bool,
        start: i64,
        data: *mut f32,
        frames: usize,
        slots: usize,
    );
}

#[unsafe(no_mangle)]
extern "C" fn clipp_record_talk_events(key: u16) -> u32 {
    crate::tray::talk_events(key)
}

pub(super) fn now() -> i64 {
    // SAFETY: reads the CoreMedia host clock without borrowing any Rust data.
    unsafe { clipp_audio_clock() }
}

const RATE: i64 = 48_000;
const FRAMES: usize = 480;
const JITTER: i64 = RATE / 20;

#[cfg(test)]
pub(super) type FixtureAudio = [[f32; FRAMES * 2]];

// Keep nanosecond precision for video deadlines even though PCM uses 48 kHz.
pub(in crate::capture) struct VideoEpoch(i64);

impl VideoEpoch {
    pub(in crate::capture) fn elapsed(&self) -> Duration {
        // SAFETY: reads only the CoreMedia host clock, in nanoseconds.
        self.elapsed_at(unsafe { clipp_capture_now() })
    }

    fn elapsed_at(&self, now: i64) -> Duration {
        Duration::from_nanos((now - self.0).max(0) as u64)
    }
}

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

    pub(super) fn start(&self, origin_ns: i64, compressed: bool) -> VideoEpoch {
        if compressed {
            // VideoToolbox pins slot zero at worker startup. Round its host
            // timestamp to the nearest PCM sample.
            let samples = (i128::from(origin_ns) * i128::from(RATE) + 500_000_000) / 1_000_000_000;
            self.epoch.store(samples as i64, Ordering::Release);
        }
        VideoEpoch(origin_ns)
    }

    pub(super) fn first_write(&self, sample_time: impl FnOnce() -> i64) {
        // FFmpeg rebases raw video to its first arrival. Only open the PCM
        // gate here for software, never move the pinned hardware epoch.
        if self.epoch.load(Ordering::Relaxed) == 0 {
            self.epoch.store(sample_time(), Ordering::Release);
        }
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
        // packets. All audio tracks still begin at video time zero.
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

// FFmpeg can wait for the next keyframe or parser boundary before it starts
// reading PCM. Keep draining the native ring at the sample clock, even at
// 1 FPS. Allocate a backlog only when the socket actually fills.
fn send_packet(out: &mut impl Write, pending: &mut VecDeque<u8>, bytes: &[u8]) -> Result<()> {
    fn send(out: &mut impl Write, bytes: &[u8]) -> io::Result<usize> {
        loop {
            match out.write(bytes) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(0),
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                result => return result,
            }
        }
    }
    while !pending.is_empty() {
        let count = send(out, pending.as_slices().0)?;
        if count == 0 {
            break;
        }
        pending.drain(..count);
    }
    let written = if pending.is_empty() && !bytes.is_empty() {
        send(out, bytes)?
    } else {
        0
    };
    let remaining = &bytes[written..];
    const LIMIT: usize = 2 * RATE as usize * size_of::<[f32; 2]>();
    if pending.len() + remaining.len() > LIMIT {
        return Err(anyhow::anyhow!("FFmpeg stopped accepting audio").context(EncoderFailure));
    }
    pending.extend(remaining);
    Ok(())
}

// FFmpeg can wait for another input's last packet or EOF before reading
// a full socket. Service every queue and close each writer as soon as it
// empties, with one deadline for the entire drain.
fn drain(pipes: &mut Vec<(impl Write, VecDeque<u8>)>, deadline: Instant) -> Result<()> {
    loop {
        pipes.retain(|(_, pending)| !pending.is_empty());
        if pipes.is_empty() {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "FFmpeg did not drain audio");
        let mut progressed = false;
        for (writer, pending) in pipes.iter_mut() {
            let before = pending.len();
            send_packet(writer, pending, &[])?;
            progressed |= pending.len() < before;
        }
        if !progressed {
            thread::sleep(Duration::from_millis(5));
        }
    }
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
    pub(in crate::capture) fn begin_audio_drain(&self) -> bool {
        // Bound all PCM queues to the same final sample before stopping video.
        self.clock.end.store(now(), Ordering::Release);
        true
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
    pub(in crate::capture) fn needs_game_lookup(settings: &Settings) -> bool {
        // ScreenCaptureKit already follows this exact game window, even
        // while the asynchronous title lookup is pending.
        settings.target != clipp_protocol::AUTO_GAME
    }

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
    if Encoder::needs_game_lookup(settings) {
        input.set_game(game);
    }
    let output = (!settings.desktop_audio.is_empty()).then_some(input);
    let microphone = (!settings.microphone.is_empty()).then_some(input);
    audio::configure(
        cmd,
        settings,
        output,
        microphone,
        |cmd, name, source, slots| {
            let input = Arc::clone(source);
            // The bundled FFmpeg treats thread_queue_size as a muxer option.
            // Bound the input backlog in the PCM writer instead.
            let mut pipes = Vec::with_capacity(slots);
            for _ in 0..slots {
                let writer = Track::pipe(cmd, "f32le")?;
                writer.set_nonblocking(true)?;
                pipes.push((writer, VecDeque::new()));
            }
            Track::spawn(name, move |stopping| {
                let mut stereo = vec![0f32; slots * FRAMES * 2];
                let mut offset = 0;
                loop {
                    let (start, count) =
                        match input
                            .clock
                            .next(offset, stopping.load(Ordering::Relaxed), now())
                        {
                            Batch::Done => break,
                            Batch::Expired => {
                                anyhow::bail!("Audio input fell behind the video clock")
                            }
                            Batch::Wait(delay) => {
                                thread::sleep(delay);
                                continue;
                            }
                            Batch::Read { start, count } => (start, count),
                        };
                    stereo.fill(0.);
                    // SAFETY: Input's Arc keeps the mixer alive. The allocation holds
                    // slots non-overlapping stereo blocks of at least count frames.
                    unsafe {
                        clipp_audio_mix(
                            input.context(),
                            name == "mic",
                            start,
                            stereo.as_mut_ptr(),
                            count,
                            slots,
                        )
                    };
                    for (i, (writer, pending)) in pipes.iter_mut().enumerate() {
                        let samples = &mut stereo[i * count * 2..(i + 1) * count * 2];
                        // Loop converted packets through the actual sockets and graph.
                        #[cfg(test)]
                        if let Some(packets) = &input.fixture_audio {
                            let packet = if name == "mic" {
                                packets.last().unwrap()
                            } else {
                                &packets[i]
                            };
                            samples.copy_from_slice(&packet[..count * 2]);
                        }
                        // SAFETY: macOS is little-endian and samples are initialized.
                        let bytes = unsafe {
                            std::slice::from_raw_parts(
                                samples.as_ptr().cast(),
                                size_of_val(samples),
                            )
                        };
                        send_packet(writer, pending, bytes)?;
                    }
                    offset += count as i64;
                }
                if input.clock.end.load(Ordering::Acquire) != 0 {
                    drain(&mut pipes, Instant::now() + Duration::from_secs(2))?;
                }
                Ok(())
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_muxer_stalls_preserve_every_byte_in_order_and_cap_memory() -> Result<()> {
        struct Sink {
            space: usize,
            data: Vec<u8>,
        }
        impl Write for Sink {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.space == 0 {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                let n = self.space.min(data.len());
                self.data.extend_from_slice(&data[..n]);
                self.space -= n;
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut sink = Sink {
            space: 3,
            data: Vec::new(),
        };
        let mut pending = VecDeque::new();
        send_packet(&mut sink, &mut pending, b"abcd")?;
        send_packet(&mut sink, &mut pending, b"efgh")?;
        assert_eq!(sink.data, b"abc");
        sink.space = 2;
        send_packet(&mut sink, &mut pending, &[])?;
        assert_eq!(sink.data, b"abcde");
        sink.space = 7;
        send_packet(&mut sink, &mut pending, b"ijkl")?;
        assert_eq!(sink.data, b"abcdefghijkl");
        assert!(pending.is_empty());
        send_packet(&mut sink, &mut pending, &[])?;
        let second = vec![0; RATE as usize * size_of::<[f32; 2]>()];
        send_packet(&mut sink, &mut pending, &second)?;
        send_packet(&mut sink, &mut pending, &second)?;
        let error = send_packet(&mut sink, &mut pending, &[0]).unwrap_err();
        assert!(error.is::<EncoderFailure>());
        let mut pipes = vec![(sink, pending)];
        assert!(drain(&mut pipes, Instant::now()).is_err());
        assert_eq!(pipes[0].1.len(), 2 * second.len());
        pipes[0].0.space = 2 * second.len();
        drain(&mut pipes, Instant::now() + Duration::from_secs(1))?;
        assert!(pipes.is_empty());
        Ok(())
    }

    #[test]
    fn drain_closes_finished_pipes_while_another_is_blocked() -> Result<()> {
        use std::cell::Cell;

        // The muxer won't read the first input until the second reaches EOF.
        struct Pipe<'a> {
            first: bool,
            second_closed: &'a Cell<bool>,
            data: &'a mut Vec<u8>,
        }
        impl Write for Pipe<'_> {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.first && !self.second_closed.get() {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                self.data.write(data)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl Drop for Pipe<'_> {
            fn drop(&mut self) {
                if !self.first {
                    self.second_closed.set(true);
                }
            }
        }
        let closed = Cell::new(false);
        let (mut a, mut b) = (Vec::new(), Vec::new());
        let first = Pipe {
            first: true,
            second_closed: &closed,
            data: &mut a,
        };
        let second = Pipe {
            first: false,
            second_closed: &closed,
            data: &mut b,
        };
        drain(
            &mut vec![
                (first, VecDeque::from([1, 2])),
                (second, VecDeque::from([3, 4])),
            ],
            Instant::now() + Duration::from_secs(1),
        )?;
        assert_eq!(a, [1, 2]);
        assert_eq!(b, [3, 4]);
        Ok(())
    }

    #[test]
    fn delayed_first_write_keeps_the_start_snapshot_audio_and_deadlines() {
        unsafe extern "C" {
            fn clipp_first_frame_fixture(start: i64, change: i64) -> bool;
        }
        let clock = Clock::default();
        let epoch = clock.start(1_000_000_000, true);
        clock.first_write(|| panic!("hardware time zero is already pinned"));
        // After a 420 ms stall, the worker and PCM reader still start at 1 s.
        assert_eq!(epoch.elapsed_at(1_420_000_000), Duration::from_millis(420));
        assert_eq!(
            clock.next(0, false, RATE + RATE * 420 / 1000),
            Batch::Read {
                start: RATE,
                count: FRAMES
            }
        );
        // SAFETY: only synthetic surfaces and host timestamps are used.
        assert!(unsafe { clipp_first_frame_fixture(epoch.0, 1_400_000_000) });
    }

    #[test]
    fn delayed_software_start_opens_audio_only_at_the_first_raw_write() {
        let clock = Clock::default();
        clock.start(1_000_000_000, true);
        clock.reset(); // Automatic can retry on the same input.
        let epoch = clock.start(1_000_000_000, false);
        let resumed = RATE + RATE * 420 / 1000;
        assert_eq!(epoch.elapsed_at(1_420_000_000), Duration::from_millis(420));
        assert!(matches!(clock.next(0, false, resumed), Batch::Wait(_)));
        clock.first_write(|| resumed);
        assert_eq!(
            clock.next(0, false, resumed + JITTER + FRAMES as i64),
            Batch::Read {
                start: resumed,
                count: FRAMES
            }
        );
    }

    #[test]
    fn buffered_audio_uses_first_video_time_and_drains_exactly_to_stop() {
        let clock = Clock::default();
        assert!(matches!(clock.next(0, false, 1000), Batch::Wait(_)));
        assert_eq!(clock.next(0, true, 1000), Batch::Done);
        clock.start(250_000_000, true);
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
