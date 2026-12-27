//! Decode only the video when AVFoundation has no decoder for the clip.
//! Keep at most one frame in the queue. Closing or seeking cancels both the
//! probe and the reader, even if the child is blocked writing a large frame.
use super::Pixels;
use anyhow::{Context, Result, bail, ensure};
use clipp_protocol::media::{file_input, media_command, media_dir, read_limited, run_media};
use std::{
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Format {
    width: u32,
    height: u32,
    fps: u32,
}

impl Format {
    fn fit(self, bounds: (u32, u32)) -> Self {
        let scale = (f64::from(bounds.0) / f64::from(self.width))
            .min(f64::from(bounds.1) / f64::from(self.height))
            .min(1.);
        Self {
            width: (f64::from(self.width) * scale).round().max(1.) as u32,
            height: (f64::from(self.height) * scale).round().max(1.) as u32,
            fps: self.fps.min(if bounds.0 <= 640 { 24 } else { 60 }),
        }
    }
}

#[derive(Clone, Copy)]
struct Layout {
    source: Format,
    output: Format,
    hdr: bool,
    duration: f64,
    last_frame: f64,
    tracks: u32,
}

fn inspect(
    media: &Path,
    path: &Path,
    bounds: (u32, u32),
    stopped: impl Fn() -> bool,
) -> Result<Layout> {
    let mut cmd = media_command(&media.join("ffprobe"));
    cmd.args([
        "-v", "error", "-of", "json", "-show_entries",
        "format=duration:stream=codec_type,width,height,avg_frame_rate,duration,color_transfer:stream_disposition=attached_pic",
    ]);
    let bytes = run_media(
        file_input(&mut cmd, path, "mov"),
        "Read playback format",
        Duration::from_secs(8),
        stopped,
        |out| read_limited(out, 64 * 1024),
    )
    .map_err(anyhow::Error::msg)?;
    let info: serde_json::Value = serde_json::from_slice(&bytes)?;
    layout(&info, bounds)
}

fn layout(info: &serde_json::Value, bounds: (u32, u32)) -> Result<Layout> {
    let streams = info["streams"].as_array().context("Missing clip streams")?;
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
        .context("No video track")?;
    let duration = info["format"]["duration"]
        .as_str()
        .context("Missing clip duration")?
        .parse::<f64>()?;
    ensure!(
        duration.is_finite() && duration > 0.,
        "Invalid clip duration"
    );
    let dimension = |field: &str| {
        video[field]
            .as_u64()
            .filter(|v| (1..=32768).contains(v))
            .map(|v| v as u32)
            .context("Invalid source dimensions")
    };
    let rate = video["avg_frame_rate"]
        .as_str()
        .and_then(|v| v.split_once('/'))
        .and_then(|(n, d)| Some(n.parse::<f64>().ok()? / d.parse::<f64>().ok()?))
        .filter(|v| v.is_finite() && *v > 0.)
        .unwrap_or(60.);
    let source = Format {
        width: dimension("width")?,
        height: dimension("height")?,
        fps: (rate.ceil() as u32).clamp(1, 60),
    };
    let video_end = video["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.)
        .unwrap_or(duration);
    Ok(Layout {
        source,
        output: source.fit(bounds),
        hdr: matches!(
            video["color_transfer"].as_str(),
            Some("smpte2084" | "arib-std-b67")
        ),
        duration,
        // Audio can outlast the video. Start just before the last picture
        // so an accurate FFmpeg seek cannot discard it on timestamp rounding.
        last_frame: (video_end - rate.recip() - 0.001).max(0.),
        tracks: streams
            .iter()
            .filter(|s| s["codec_type"] == "audio")
            .count() as u32,
    })
}

enum Update {
    Ready(Layout),
    Frame(u64, Pixels),
    Error(String),
}

fn decode(
    media: &Path,
    path: &Path,
    layout: Layout,
    seconds: f64,
    tx: &SyncSender<Update>,
    requested: &AtomicU64,
    stopped: impl Fn() -> bool,
) -> Result<()> {
    let mut cmd = media_command(&media.join("ffmpeg"));
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-filter_threads",
        "1",
        "-threads",
        "2",
        "-ss",
        &format!("{:.6}", seconds.min(layout.last_frame)),
    ]);
    let Format { width, height, fps } = layout.output;
    let mut filter = format!("fps={fps}:start_time=0:eof_action=pass,scale={width}:{height}");
    if layout.hdr {
        // Slint consumes sRGB bytes. Have the bundled scaler tone map the
        // tagged HDR source before quantization, preserving highlight detail.
        filter.push_str(":out_primaries=bt709:out_transfer=srgb:intent=perceptual");
    }
    file_input(&mut cmd, path, "mov").args([
        "-map", "0:V:0", "-an", "-vf", &filter, "-threads", "1", "-pix_fmt", "rgba", "-f",
        "rawvideo", "pipe:1",
    ]);
    run_media(
        &mut cmd,
        "Software playback",
        Duration::from_secs(24 * 3600),
        stopped,
        |mut out| {
            for index in 0.. {
                let mut pixels = Pixels::new(width, height);
                match out.read_exact(pixels.make_mut_bytes()) {
                    Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
                    result => result?,
                }
                // Skip late frames, but still present progress if the decoder
                // stays behind the clock (e.g. high-resolution AV1 at 2x).
                if index < requested.load(Ordering::Relaxed)
                    && !index.is_multiple_of((fps / 8).max(1).into())
                {
                    continue;
                }
                if tx.send(Update::Frame(index, pixels)).is_err() {
                    break;
                }
            }
            Ok(Vec::new())
        },
    )
    .map_err(anyhow::Error::msg)?;
    Ok(())
}

pub(super) struct Decoder {
    path: PathBuf,
    bounds: (u32, u32),
    pending_resize: Option<((u32, u32), Instant)>,
    layout: Option<Layout>,
    updates: Receiver<Update>,
    stop: Arc<AtomicBool>,
    start: f64,
    requested: Arc<AtomicU64>,
    next: u64,
    received: bool,
}

impl Decoder {
    pub fn start(path: &Path, bounds: (u32, u32)) -> Result<Self> {
        Self::spawn(path.to_owned(), bounds, None, 0.)
    }

    fn spawn(
        path: PathBuf,
        bounds: (u32, u32),
        layout: Option<Layout>,
        seconds: f64,
    ) -> Result<Self> {
        let media = media_dir()?;
        let (tx, updates) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let requested = Arc::new(AtomicU64::default());
        let clock = requested.clone();
        let source = path.clone();
        std::thread::Builder::new()
            .name("video-decoder".into())
            .spawn(move || {
                // A seek must not leave the previous decoder consuming resources.
                static OWNER: Mutex<()> = Mutex::new(());
                let _guard = OWNER.lock().unwrap_or_else(|e| e.into_inner());
                let stopped = || cancelled.load(Ordering::Acquire);
                let run = || -> Result<()> {
                    if stopped() {
                        return Ok(());
                    }
                    let format = match layout {
                        Some(layout) => layout,
                        None => {
                            let info = inspect(&media, &source, bounds, stopped)?;
                            if tx.send(Update::Ready(info)).is_err() {
                                return Ok(());
                            }
                            info
                        }
                    };
                    if stopped() {
                        return Ok(());
                    }
                    decode(&media, &source, format, seconds, &tx, &clock, stopped)
                };
                if let Err(error) = run() {
                    let _ = tx.send(Update::Error(error.to_string()));
                }
            })?;
        Ok(Self {
            path,
            bounds,
            pending_resize: None,
            layout,
            updates,
            stop,
            start: seconds,
            requested,
            next: 0,
            received: false,
        })
    }

    pub fn preparing(&self) -> bool {
        self.layout.is_none()
    }

    pub fn prepare(&mut self) -> Result<Option<(f64, u32)>> {
        match self.updates.try_recv() {
            Ok(Update::Ready(info)) => {
                self.layout = Some(info);
                Ok(Some((info.duration, info.tracks)))
            }
            Ok(Update::Error(error)) => bail!(error),
            Err(TryRecvError::Empty) => Ok(None),
            _ => bail!("Could not read the playback format"),
        }
    }

    pub fn seek(&mut self, seconds: f64) -> Result<()> {
        *self = Self::spawn(self.path.clone(), self.bounds, self.layout, seconds)?;
        Ok(())
    }

    pub fn resize(&mut self, bounds: (u32, u32), seconds: f64, now: Instant) -> Result<bool> {
        if !self.received || bounds == self.bounds || bounds.0 <= 1 || bounds.1 <= 1 {
            self.pending_resize = None;
            return Ok(false);
        }
        // Keep displaying the old frames during a window drag. Once settled,
        // fit the original clip, never an already downscaled preview.
        let Some((_, since)) = self.pending_resize.filter(|(size, _)| *size == bounds) else {
            self.pending_resize = Some((bounds, now));
            return Ok(false);
        };
        if now.duration_since(since) < Duration::from_millis(180) {
            return Ok(false);
        }
        self.pending_resize = None;
        self.bounds = bounds;
        let mut layout = self.layout.context("Video format is not ready")?;
        let output = layout.source.fit(bounds);
        if output == layout.output {
            return Ok(false);
        }
        layout.output = output;
        *self = Self::spawn(self.path.clone(), bounds, Some(layout), seconds)?;
        Ok(true)
    }

    pub fn frame(&mut self, position: f64) -> Result<Option<Pixels>> {
        let layout = self.layout.context("Video format is not ready")?;
        let index = ((position - self.start) * f64::from(layout.output.fps)) as u64;
        self.requested.store(index, Ordering::Relaxed);
        let mut newest = None;
        // Never block the UI waiting for the next presentation time.
        while !self.received || self.next <= index {
            match self.updates.try_recv() {
                Ok(Update::Frame(index, pixels)) => {
                    newest = Some(pixels);
                    self.next = index + 1;
                    self.received = true;
                }
                Ok(Update::Error(error)) => bail!(error),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) if self.received => break,
                _ => bail!("No decoded video frames"),
            }
        }
        Ok(newest)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn preview_caps_and_invalid_metadata() -> Result<()> {
        let mut info = serde_json::json!({
            "streams": [
                {"codec_type":"video", "disposition":{"attached_pic":1}},
                {"codec_type":"video", "width":3840, "height":2160, "avg_frame_rate":"120/1"},
                {"codec_type":"audio"}, {"codec_type":"audio"}
            ],
            "format":{"duration":"30.125"}
        });
        let preview = layout(&info, (640, 480))?.output;
        assert_eq!((preview.width, preview.height, preview.fps), (640, 360, 24));
        let movie = layout(&info, (1440, 900))?;
        let full = movie.output;
        assert_eq!((full.width, full.height, full.fps), (1440, 810, 60));
        assert_eq!((movie.duration, movie.tracks), (30.125, 2));
        assert_eq!(movie.source.fit((640, 480)), preview);
        info["format"]["duration"] = "NaN".into();
        assert!(layout(&info, (640, 480)).is_err());
        Ok(())
    }

    fn wait<T>(mut step: impl FnMut() -> Result<Option<T>>) -> Result<T> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(value) = step()? {
                return Ok(value);
            }
            ensure!(Instant::now() < deadline, "Timed out waiting for AV1");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn av1(path: &Path, source: &str) -> Result<()> {
        let ok = Command::new(media_dir()?.join("ffmpeg"))
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                source,
                "-c:v",
                "libaom-av1",
                "-usage",
                "realtime",
                "-cpu-used",
                "8",
                "-lag-in-frames",
                "0",
                "-threads",
                "2",
            ])
            .arg(path)
            .status()?;
        ensure!(ok.success(), "Create AV1 fixture");
        Ok(())
    }

    #[test]
    fn software_av1_tone_maps_hdr_before_converting_to_rgba() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        for transfer in ["smpte2084", "arib-std-b67"] {
            let path = tmp.path().join(format!("{transfer}.mp4"));
            // A neutral 10-bit ramp spanning the video range. Interpreting
            // the source as SDR gives about 183 at x=115 for both curves.
            let source = format!(
                "nullsrc=size=320x90:rate=5:duration=1,format=yuv420p10le,\
                 geq=lum='64+876*X/W':cb='512':cr='512',\
                 setparams=range=tv:color_primaries=bt2020:color_trc={transfer}:colorspace=bt2020nc"
            );
            av1(&path, &source)?;
            let mut decoder = Decoder::start(&path, (160, 90))?;
            wait(|| decoder.prepare())?;
            let frame = wait(|| decoder.frame(0.))?;
            let luma = |x: usize| frame.as_bytes()[x * 4];
            let expected = if transfer == "smpte2084" { 195 } else { 159 };
            assert!(
                luma(115).abs_diff(expected) <= 7,
                "{transfer}: {}",
                luma(115)
            );
            assert!(luma(135) < luma(155));
        }
        Ok(())
    }

    #[test]
    fn resizing_waits_for_stable_bounds_and_keeps_the_playhead() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("resize.mp4");
        av1(
            &path,
            "color=red:s=160x90:r=24:d=3,drawbox=color=lime:t=fill:enable='gte(t,1)'",
        )?;
        let mut decoder = Decoder::start(&path, (80, 60))?;
        wait(|| decoder.prepare())?;
        let first = wait(|| decoder.frame(0.))?;
        assert_eq!((first.width(), first.height()), (80, 45));
        assert!(first.as_bytes()[0] > 170);
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert!(!decoder.resize((100, 80), 1.5, at(0))?);
        assert!(!decoder.resize((320, 180), 1.5, at(150))?);
        assert!(!decoder.resize((320, 180), 1.5, at(200))?);
        assert!(decoder.resize((320, 180), 1.5, at(350))?);
        let full = wait(|| decoder.frame(1.5))?;
        assert_eq!((full.width(), full.height()), (160, 90));
        assert!(full.as_bytes()[1] > 170);
        // Enlarging beyond the native resolution needs no new reader.
        assert!(!decoder.resize((400, 300), 1.5, at(400))?);
        assert!(!decoder.resize((400, 300), 1.5, at(600))?);
        assert!(!decoder.resize((80, 60), 1.5, at(650))?);
        assert!(decoder.resize((80, 60), 1.5, at(850))?);
        let small = wait(|| decoder.frame(1.5))?;
        assert_eq!((small.width(), small.height()), (80, 45));
        assert!(small.as_bytes()[1] > 170);
        Ok(())
    }

    #[test]
    fn decodes_av1_and_replaces_a_blocked_reader_on_seek() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("game #2.mp4");
        av1(
            &path,
            "color=red:s=160x90:r=24:d=3,drawbox=color=lime:t=fill:enable='gte(t,1)'",
        )?;
        let mut decoder = Decoder::start(&path, (640, 480))?;
        let (duration, tracks) = wait(|| decoder.prepare())?;
        assert!((duration - 3.).abs() < 0.05 && tracks == 0);
        let first = wait(|| decoder.frame(0.))?;
        assert!(first.as_bytes()[0] > 170);
        assert!(decoder.frame(0.)?.is_none());
        decoder.seek(1.5)?;
        let sought = wait(|| decoder.frame(1.5))?;
        assert!(sought.as_bytes()[1] > 170);
        decoder.seek(duration - 0.000_001)?;
        let last = wait(|| decoder.frame(duration))?;
        assert!(last.as_bytes()[1] > 170);
        Ok(())
    }
}
