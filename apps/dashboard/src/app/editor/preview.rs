//! The video player owns time. Decode the mix and isolated tracks together
//! into a bounded queue. Faders change the next output buffer without seeking.
use anyhow::Result;
use clipp_protocol::media::{executable, file_input, media_command, media_dir, run_media};
use std::{
    io::Read,
    path::Path,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(any(windows, target_os = "macos"))]
mod device;
#[cfg(target_os = "linux")]
mod pulse;

pub(in crate::app) struct Preview {
    state: Arc<State>,
    rate: f32,
    start: u64,
    end: u64,
    tracks: Vec<usize>,
}

#[derive(Clone)]
pub(super) struct Controls {
    pub position: u64,
    pub updated: Instant,
    pub weights: Vec<f32>,
    pub volume: f32,
}

struct State {
    controls: Mutex<Controls>,
    stopped: AtomicBool,
    failed: AtomicBool,
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.state.stopped.store(true, Ordering::Release);
    }
}

impl Preview {
    pub(super) fn start(
        path: &Path,
        tracks: Vec<usize>,
        rate: f32,
        end: u64,
        controls: Controls,
    ) -> Result<Self> {
        let start = controls.position;
        let state = Arc::new(State {
            controls: Mutex::new(controls),
            stopped: AtomicBool::new(false),
            failed: AtomicBool::new(false),
        });
        let preview = Self {
            state: state.clone(),
            rate,
            start,
            end,
            tracks: tracks.clone(),
        };
        let path = path.to_owned();
        thread::Builder::new()
            .name("mix-preview".into())
            .spawn(move || {
                // A restart can arrive while a previous child is shutting down.
                static DECODER: Mutex<()> = Mutex::new(());
                let _guard = DECODER.lock().unwrap_or_else(|e| e.into_inner());
                if state.stopped.load(Ordering::Acquire) {
                    return;
                }
                if let Err(error) = play(&path, &tracks, rate, start, end, state.clone())
                    && !state.stopped.load(Ordering::Acquire)
                {
                    eprintln!("Mixer preview: {error:#}");
                    state.failed.store(true, Ordering::Release);
                }
            })?;
        Ok(preview)
    }

    pub(super) fn sync(&self, tracks: &[usize], rate: f32, end: u64, controls: &Controls) -> bool {
        let mut last = self.state.controls.lock().unwrap();
        let elapsed = last.updated.elapsed().as_secs_f64() * f64::from(rate);
        let predicted = last.position + (elapsed * 1e6) as u64;
        if rate != self.rate
            || end != self.end
            || self.tracks != tracks
            || controls.position < self.start
            || controls.position.abs_diff(predicted) > 100_000
        {
            return false;
        }
        last.clone_from(controls);
        true
    }

    pub(super) fn failed(&self) -> bool {
        self.state.failed.load(Ordering::Acquire)
    }
}

fn decoder(
    ffmpeg: &Path,
    path: &Path,
    tracks: &[usize],
    start: u64,
    span: u64,
    rate: f32,
    hz: u32,
) -> Command {
    let mut cmd = media_command(ffmpeg);
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "1",
        "-ss",
        &format!("{start}us"),
    ]);
    file_input(&mut cmd, path, "mov");
    let mut chains = Vec::new();
    let mut inputs = String::new();
    for (i, track) in tracks.iter().enumerate() {
        // Align late starts and pad shorter streams before amerge. Identical
        // stereo layouts overlap, so amerge preserves the input channel order.
        chains.push(format!("[0:a:{track}]aresample=48000:first_pts=0,aformat=channel_layouts=stereo,asetrate={},aresample={hz},aformat=sample_fmts=flt:channel_layouts=stereo,apad[t{i}]", (48000. * rate) as u32));
        inputs.push_str(&format!("[t{i}]"));
    }
    chains.push(if tracks.len() == 1 {
        format!("{inputs}anull[out]")
    } else {
        format!("{inputs}amerge=inputs={}[out]", tracks.len())
    });
    cmd.args([
        "-filter_complex_threads",
        "1",
        "-filter_complex",
        &chains.join(";"),
        "-map",
        "[out]",
        "-t",
        &format!("{}us", (span as f64 / f64::from(rate)) as u64),
        "-f",
        "f32le",
        "pipe:1",
    ]);
    cmd
}

fn play(
    path: &Path,
    tracks: &[usize],
    rate: f32,
    start: u64,
    end: u64,
    state: Arc<State>,
) -> Result<()> {
    let ffmpeg = media_dir()?.join(executable("ffmpeg"));
    let (tx, rx) = mpsc::sync_channel(12);
    let channels = tracks.len() * 2;
    let sink = Sink {
        state: state.clone(),
        rx,
        block: vec![],
        cursor: 0,
        index: 0,
        start,
        rate,
    };
    #[cfg(target_os = "linux")]
    let (hz, _stream) = pulse::open(sink)?;
    #[cfg(any(windows, target_os = "macos"))]
    let (hz, _stream) = device::open(sink)?;
    let stopped = || state.stopped.load(Ordering::Acquire) || state.failed.load(Ordering::Acquire);
    let mut cmd = decoder(&ffmpeg, path, tracks, start, end - start, rate, hz);
    run_media(
        &mut cmd,
        "Audio preview",
        Duration::from_secs(24 * 3600),
        stopped,
        |mut out| {
            let mut bytes = vec![0; (hz as usize / 100) * channels * 4];
            while !stopped() {
                let mut used = 0;
                while used < bytes.len() {
                    let read = out.read(&mut bytes[used..])?;
                    if read == 0 {
                        break;
                    }
                    used += read;
                }
                if used == 0 {
                    break;
                }
                let mut block: Vec<f32> = bytes[..used]
                    .chunks_exact(4)
                    .map(|p| f32::from_le_bytes(p.try_into().unwrap()))
                    .collect();
                loop {
                    match tx.try_send(block) {
                        Ok(()) => break,
                        Err(TrySendError::Full(data)) if !stopped() => {
                            block = data;
                            thread::sleep(Duration::from_millis(3));
                        }
                        Err(_) => return Ok(Vec::new()),
                    }
                }
            }
            Ok(Vec::new())
        },
    )
    .map_err(anyhow::Error::msg)?;
    // The final buffers still belong to the sink after FFmpeg exits.
    while !stopped() && state.controls.lock().unwrap().position < end {
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

struct Sink {
    state: Arc<State>,
    rx: Receiver<Vec<f32>>,
    block: Vec<f32>,
    cursor: usize,
    index: u64,
    start: u64,
    rate: f32,
}

impl Sink {
    fn render(&mut self, hz: u32, frames: usize, mut emit: impl FnMut(usize, [f32; 2])) {
        if self.state.stopped.load(Ordering::Acquire) {
            return;
        }
        let Ok(current) = self.state.controls.try_lock() else {
            return;
        };
        let elapsed = current.updated.elapsed().as_secs_f64();
        if elapsed > 0.15 {
            return;
        }
        let seconds = (current.position - self.start) as f64 / 1e6 / f64::from(self.rate) + elapsed;
        let target = (seconds * f64::from(hz)) as u64;
        let tolerance = u64::from(hz) / 30;
        let stride = current.weights.len() * 2;
        let mut written = 0;
        while written < frames {
            if self.index > target + written as u64 + tolerance {
                return;
            }
            if self.cursor + stride > self.block.len() {
                let Ok(next) = self.rx.try_recv() else {
                    return;
                };
                self.block = next;
                self.cursor = 0;
            }
            if self.index + tolerance >= target + written as u64 {
                let mut stereo = [0.; 2];
                for (pair, gain) in self.block[self.cursor..]
                    .chunks_exact(2)
                    .zip(&current.weights)
                {
                    stereo[0] += pair[0] * gain;
                    stereo[1] += pair[1] * gain;
                }
                emit(written, stereo.map(|s| protect(s) * current.volume));
                written += 1;
            }
            self.cursor += stride;
            self.index += 1;
        }
    }
}

// Matches the engine's aeval filter. Keep ordinary levels linear and
// reserve a little headroom for peaks introduced by AAC encoding.
fn protect(sample: f32) -> f32 {
    if sample.abs() <= 0.9 {
        sample
    } else {
        sample.signum() * (0.9 + 0.07 * ((sample.abs() - 0.9) / 0.07).tanh())
    }
}

#[test]
fn live_faders_skip_the_full_mix_limit_peaks_and_follow_the_clock() {
    let (tx, rx) = mpsc::sync_channel(2);
    let controls = Controls {
        position: 1_000_000,
        updated: Instant::now(),
        weights: vec![0., 0.7, 0.],
        volume: 1.,
    };
    let state = Arc::new(State {
        controls: Mutex::new(controls.clone()),
        stopped: AtomicBool::new(false),
        failed: AtomicBool::new(false),
    });
    let preview = Preview {
        state: state.clone(),
        start: 1_000_000,
        end: 2_000_000,
        rate: 1.,
        tracks: vec![0, 1, 2],
    };
    let mut sink = Sink {
        state: state.clone(),
        rx,
        block: vec![],
        cursor: 0,
        index: 0,
        start: 1_000_000,
        rate: 1.,
    };
    tx.send([0.75, 0.75, 0.5, -0.5, 0.1, 0.1].repeat(4800))
        .unwrap();
    let mut render = || {
        let mut output = [0.; 2];
        sink.render(48000, 1, |_, s| output = s);
        output
    };
    assert_eq!(render(), [0.35, -0.35]);
    let mut next = controls;
    next.updated = Instant::now();
    next.weights = vec![0., 2., 2.];
    assert!(preview.sync(&[0, 1, 2], 1., 2_000_000, &next));
    let loud = render();
    assert!((0.9..=0.971).contains(&loud[0]));
    assert_eq!(loud[1], -0.8);
    next.volume = 0.;
    assert!(preview.sync(&[0, 1, 2], 1., 2_000_000, &next));
    assert_eq!(render(), [0.; 2]);
    next.position = 1_900_000;
    assert!(!preview.sync(&[0, 1, 2], 1., 2_000_000, &next));
    drop(preview);
    assert!(state.stopped.load(Ordering::Acquire));
}
