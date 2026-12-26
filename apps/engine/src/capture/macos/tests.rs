//! Exercise the real video writer, audio sockets, segmenter and recovery path
//! without opening a stream or enumerating any part of the user's desktop.
use super::{Encoder, Input, Prepared};
use crate::capture::spool::{self, Job, Segments};
use anyhow::{Context, Result, ensure};
use clipp_protocol::{Encoding, Preferences, Settings, VideoFormat};
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

fn round_trip(tools: &Path, format: VideoFormat, encoder: &str) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let run = dir.path().join("input");
    fs::create_dir(&run)?;
    let settings = Settings {
        width: 318,
        height: 180,
        fps: 12,
        bitrate_kbps: 800,
        encoder: encoder.into(),
        microphone: "fixture".into(),
        encoding: Some(Encoding {
            format,
            performance: true,
            suppress_mic_noise: true,
            ..Default::default()
        }),
        preferences: Some(Preferences {
            separate_tracks: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    let prepared = Prepared {
        video: Arc::new(Input::fixture(&settings)?),
    };
    if encoder == "videotoolbox"
        && let Err(error) = prepared.video.encode(true)
    {
        if error
            .to_string()
            .starts_with("No VideoToolbox hardware encoder")
        {
            eprintln!("{format:?}: {error}");
            return Ok(());
        }
        return Err(error);
    }
    let mut worker = Encoder::spawn(&run, &settings, &prepared, encoder, None)?;
    let second = run.join(Segments::for_codec(format.codec()).part(1));
    let deadline = Instant::now() + Duration::from_secs(8);
    while !second.is_file() {
        if let Some(error) = worker.input_error() {
            anyhow::bail!("{error}");
        }
        ensure!(
            worker.child.try_wait()?.is_none() && Instant::now() < deadline,
            "No second segment: {}",
            worker.message()
        );
        thread::sleep(Duration::from_millis(50));
    }
    worker.finish()?;
    drop(worker);

    let mut job = Job::create(dir.path(), "Session", spool::id(), 1, None, None)?;
    job.bookmark(1.25)?;
    job.finish_at(2.)?;
    job.pin(&run, 2)?;
    fs::remove_dir_all(run)?;
    let mut recovered = Job::load(job.dir)?;
    recovered.pin(&run, 2)?;
    assert!(recovered.ready());
    let (path, _) = spool::export(&recovered.dir, tools, dir.path())?;
    let meta = fs::read(path.with_extension("bookmarks.json"))?;
    assert_eq!(
        serde_json::from_slice::<Value>(&meta)?["timestamps_ms"][0],
        250
    );
    let probe = Command::new(tools.join("ffprobe"))
        .args(["-v", "error", "-show_streams", "-of", "json"])
        .arg(&path)
        .output()?;
    ensure!(
        probe.status.success(),
        "{}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let data: Value = serde_json::from_slice(&probe.stdout)?;
    let tracks = data["streams"].as_array().context("Missing streams")?;
    assert_eq!(tracks.len(), 4);
    assert_eq!(tracks[0]["codec_name"], format.codec());
    assert_eq!(tracks[0]["width"], settings.width);
    assert_eq!(tracks[0]["height"], settings.height);
    if format.hdr() {
        assert_eq!(tracks[0]["color_transfer"], "smpte2084");
        assert_eq!(tracks[0]["color_primaries"], "bt2020");
        assert_eq!(tracks[0]["pix_fmt"], "yuv420p10le");
    }
    for track in &tracks[1..] {
        assert_eq!(track["codec_name"], "aac");
        assert_eq!(track["sample_rate"], "48000");
    }
    let decoded = Command::new(tools.join("ffmpeg"))
        .args(["-v", "error", "-xerror", "-i"])
        .arg(&path)
        .args([
            "-an",
            "-frames:v",
            "1",
            "-pix_fmt",
            "gray",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .output()?;
    ensure!(
        decoded.status.success(),
        "{}",
        String::from_utf8_lossy(&decoded.stderr)
    );
    let pixels = &decoded.stdout;
    assert_eq!(pixels.len(), (settings.width * settings.height) as usize);
    for row in pixels.chunks_exact(settings.width as usize) {
        ensure!(
            row[30] < 100 && row[280] > 140,
            "Plane padding leaked into the image"
        );
    }
    eprintln!("{format:?} {encoder} recovered and decoded with three audio tracks");
    Ok(())
}

#[test]
fn native_encoder_segments_round_trip() -> Result<()> {
    let tools = clipp_protocol::media::media_dir()?;
    for format in [
        VideoFormat::H264,
        VideoFormat::Hevc,
        VideoFormat::Av1,
        VideoFormat::HevcHdr,
        VideoFormat::Av1Hdr,
    ] {
        round_trip(&tools, format, "software").with_context(|| format!("{format:?} software"))?;
        if format.codec() != "av1" && (!format.hdr() || cfg!(target_arch = "aarch64")) {
            round_trip(&tools, format, "videotoolbox")
                .with_context(|| format!("{format:?} hardware"))?;
        }
    }
    Ok(())
}
