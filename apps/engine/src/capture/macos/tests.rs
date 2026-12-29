//! Exercise the real video writer, audio sockets, segmenter and recovery path
//! without opening a stream or enumerating any part of the user's desktop.
use super::{Encoder, Input, Prepared};
use crate::capture::spool::{self, Job, Segments};
use anyhow::{Context, Result, ensure};
use clipp_protocol::{ApplicationAudio, AudioTracks, Encoding, Preferences, Settings, VideoFormat};
use serde_json::Value;
use std::{
    fs,
    os::fd::AsRawFd,
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

unsafe extern "C" {
    fn clipp_pcm_fixture(
        output: *mut f32,
        allowed: bool,
        late: bool,
        resample: bool,
        cycles: u32,
    ) -> bool;
    fn clipp_talk_fixture() -> bool;
    fn clipp_talk_gap_fixture(key: u16) -> bool;
    fn clipp_talk_clock_fixture() -> bool;
    fn clipp_audio_start_fixture() -> bool;
    fn clipp_png_fixture(fd: i32) -> bool;
    fn clipp_frame_status_fixture(context: *mut std::ffi::c_void) -> bool;
    fn clipp_video_timing_fixture(blocked: bool) -> bool;
    fn clipp_sustained_lag_fixture() -> bool;
}

#[test]
fn delayed_video_worker_never_backdates_a_new_scene() {
    // SAFETY: synthetic surfaces and host times, no encoder or stream.
    assert!(unsafe { clipp_video_timing_fixture(false) });
}

#[test]
fn blocked_video_write_repeats_the_last_eligible_scene() {
    // SAFETY: the fixture simulates a stall without blocking or opening a stream.
    assert!(unsafe { clipp_video_timing_fixture(true) });
}

#[test]
fn sustained_video_lag_advances_without_backdating() {
    // SAFETY: synthetic host times and surface identities only.
    assert!(unsafe { clipp_sustained_lag_fixture() });
}

#[test]
fn a_static_desktop_keeps_the_first_frame_only_while_sharing() -> Result<()> {
    let input = Input::fixture(&Settings {
        width: 256,
        height: 128,
        ..Default::default()
    })?;
    // SAFETY: this test is the sole owner of the synthetic screen.
    assert!(unsafe { clipp_frame_status_fixture(input.context()) });
    Ok(())
}

#[test]
fn game_audio_waits_for_selected_sources_and_switches_at_the_correct_sample() {
    // SAFETY: synthetic PIDs, PCM and completion signals, no live stream.
    assert!(unsafe { clipp_audio_start_fixture() });
}

#[test]
fn push_to_talk_rejects_bursts_before_each_press_and_untrusted_times() {
    // SAFETY: this fixture uses synthetic CoreMedia times and no desktop input.
    assert!(unsafe { clipp_talk_fixture() });
}

#[test]
fn push_to_talk_rejects_audio_between_unobserved_release_and_repress() {
    for key in [0xa3, 0xa5, 4] {
        // SAFETY: synthetic event counts and timestamps, no desktop input.
        assert!(unsafe { clipp_talk_gap_fixture(key) }, "key {key:#x}");
    }
}

#[test]
fn push_to_talk_checks_queued_packets_on_the_stream_clock_and_mutes_without_it() {
    // SAFETY: a synthetic CoreMedia timebase without a device or stream.
    assert!(unsafe { clipp_talk_clock_fixture() });
}

fn packet(allowed: bool, late: bool, resample: bool, cycles: u32) -> [f32; 480 * 2] {
    let mut output = [0f32; 480 * 2];
    // SAFETY: the fixture writes exactly 480 stereo samples.
    assert!(unsafe { clipp_pcm_fixture(output.as_mut_ptr(), allowed, late, resample, cycles) });
    output
}

#[test]
fn microphone_gate_levels_and_expired_audio_slots() {
    let mix = |allowed, late, resample| packet(allowed, late, resample, 0);
    assert!(
        mix(true, false, false)
            .chunks_exact(2)
            .all(|s| s == [0.25, -0.125])
    );
    assert_eq!(mix(false, false, false), [0.; 960]);
    assert_eq!(mix(true, true, false), [0.; 960]);
    let converted = mix(true, false, true);
    // Sample-rate conversion can prime the first packet. Check its interior.
    assert!(
        converted[200..600]
            .chunks_exact(2)
            .all(|s| (s[0] - 0.25).abs() < 0.01 && (s[1] + 0.125).abs() < 0.01)
    );
}

#[test]
fn image_io_writes_png_to_the_owned_file_descriptor() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("screenshot.capture");
    let file = fs::File::create_new(&path)?;
    // SAFETY: the bridge completes encoding before this borrowed file is dropped.
    assert!(unsafe { clipp_png_fixture(file.as_raw_fd()) });
    drop(file);
    let mut reader = png::Decoder::new(std::io::Cursor::new(fs::read(path)?)).read_info()?;
    let mut pixels = [0; 8];
    let image = reader.next_frame(&mut pixels)?;
    assert_eq!((image.width, image.height), (2, 1));
    assert_eq!(pixels, [255, 0, 0, 255, 0, 0, 255, 255]);
    Ok(())
}

// A segment cut can shift the AAC phase. Measure both quadratures to
// distinguish the two sources without depending on the cut position.
fn amplitude(pcm: &[u8], hz: f64) -> f64 {
    let (mut sine, mut cosine) = (0., 0.);
    for (i, chunk) in pcm.chunks_exact(4).enumerate() {
        let sample = f64::from(f32::from_le_bytes(chunk.try_into().unwrap()));
        let (s, c) = (std::f64::consts::TAU * hz * i as f64 / 48_000.).sin_cos();
        sine += sample * s;
        cosine += sample * c;
    }
    2. * sine.hypot(cosine) / (pcm.len() / 4) as f64
}

fn check_audio(tools: &Path, path: &Path, tracks: &[Value]) -> Result<()> {
    let time = |track: &Value, key: &str| -> Result<f64> {
        Ok(track[key]
            .as_str()
            .context("Missing stream time")?
            .parse()?)
    };
    let video = time(&tracks[0], "duration")?;
    let start = time(&tracks[0], "start_time")?;
    ensure!(
        (video - 1.).abs() < 0.09,
        "Unexpected video duration {video}"
    );
    for (index, track) in tracks[1..].iter().enumerate() {
        assert_eq!(track["codec_name"], "aac");
        assert_eq!(track["sample_rate"], "48000");
        let duration = time(track, "duration")?;
        let delay = time(track, "start_time")? - start;
        ensure!(
            delay.abs() < 0.05 && (duration - video).abs() < 0.05,
            "Audio {index} starts {delay}s from video and lasts {duration}s vs {video}s"
        );
        let decoded = Command::new(tools.join("ffmpeg"))
            .args(["-v", "error", "-xerror", "-i"])
            .arg(path)
            .args([
                "-map",
                &format!("0:a:{index}"),
                "-ac",
                "1",
                "-f",
                "f32le",
                "pipe:1",
            ])
            .output()?;
        ensure!(
            decoded.status.success(),
            "{}",
            String::from_utf8_lossy(&decoded.stderr)
        );
        let pcm = &decoded.stdout;
        let seconds = pcm.len() as f64 / (4. * 48_000.);
        ensure!(
            (seconds - video).abs() < 0.05,
            "Audio {index} decoded {seconds}s vs {video}s"
        );
        assert_eq!(track["channels"], 2);
        assert_eq!(track["disposition"]["default"], u8::from(index == 0));
        for (slot, frequency) in [(1, 500.), (2, 1300.), (3, 900.), (4, 1700.)] {
            let level = amplitude(pcm, frequency);
            let present = (index == 0 && slot < tracks.len() - 1) || index == slot;
            ensure!(
                if present { level > 0.1 } else { level < 0.01 },
                "Audio {index} has amplitude {level} at {frequency} Hz"
            );
        }
    }
    Ok(())
}

fn hardware_unavailable(error: &str) -> bool {
    // kVTCouldNotFindVideoEncoderErr and kVTVideoEncoderNotAvailableNowErr.
    matches!(
        error,
        "No VideoToolbox hardware encoder for this format (-12908)"
            | "No VideoToolbox hardware encoder for this format (-12915)"
    )
}

#[test]
fn only_unavailable_hardware_can_skip_a_round_trip() {
    let creation = |status| format!("No VideoToolbox hardware encoder for this format ({status})");
    assert!(hardware_unavailable(&creation(-12908)));
    assert!(hardware_unavailable(&creation(-12915)));
    assert!(!hardware_unavailable(&creation(-12902))); // kVTParameterErr
    assert!(!hardware_unavailable("Configuration rejected (-12908)"));
    assert!(!hardware_unavailable(&format!(
        "{}: failed",
        creation(-12908)
    )));
}

fn round_trip(format: VideoFormat, encoder: &str) -> Result<()> {
    record_fixture(format, encoder, false)
}

#[test]
fn application_tracks_survive_segment_recovery() -> Result<()> {
    record_fixture(VideoFormat::H264, "software", true)
}

fn record_fixture(format: VideoFormat, encoder: &str, apps: bool) -> Result<()> {
    // Run each encoder independently, but never contend for the same real-time
    // hardware or CPU budget. A failed assertion must not skip the next codec.
    static LIVE_ENCODER: Mutex<()> = Mutex::new(());
    let _slot = LIVE_ENCODER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tools = clipp_protocol::media::media_dir()?;
    let dir = tempfile::tempdir()?;
    let run = dir.path().join("input");
    fs::create_dir(&run)?;
    let mut settings = Settings {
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
            audio_tracks: AudioTracks::Separate,
            ..Default::default()
        }),
        ..Default::default()
    };
    // Integer cycles per 10 ms packet create continuous, distinct tones.
    let mut packets = vec![packet(true, false, false, 5)];
    if apps {
        settings.desktop_audio = clipp_protocol::APPLICATION_AUDIO.into();
        let prefs = settings.preferences.as_mut().unwrap();
        prefs.audio_tracks = AudioTracks::PerApplication;
        prefs.game_volume = Some(100);
        for i in 0..8 {
            prefs.applications.push(ApplicationAudio {
                executable: format!("/private/Apps/Chat{i}").into(),
                volume: 100,
            });
            packets.push(match i {
                0 => packet(true, false, false, 9),
                1 => packet(true, false, false, 17),
                _ => [0.; 960],
            });
        }
    }
    packets.push(packet(true, false, false, 13));
    let mut video = Input::fixture(&settings)?;
    video.fixture_audio = Some(packets.into_boxed_slice());
    let prepared = Prepared {
        video: Arc::new(video),
    };
    let mut worker = match Encoder::spawn(&run, &settings, &prepared, encoder, None) {
        Ok(worker) => worker,
        Err(error) if encoder == "videotoolbox" && hardware_unavailable(&error.to_string()) => {
            eprintln!("Skipping {format:?} hardware round trip. {error}");
            return Ok(());
        }
        Err(error) => return Err(error),
    };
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

    let names = crate::capture::tracks::names(&settings);
    let mut job = Job::create(
        dir.path(),
        "Session",
        spool::id(),
        1,
        None,
        None,
        names.clone(),
    )?;
    job.bookmark(1.25)?;
    job.finish_at(2.)?;
    job.pin(&run, 2)?;
    fs::remove_dir_all(&run)?;
    let mut recovered = Job::load(job.dir)?;
    recovered.pin(&run, 2)?;
    assert!(recovered.ready());
    let (path, _) = spool::export(&recovered.dir, &tools, dir.path())?;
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
    assert_eq!(tracks.len(), if apps { 12 } else { 4 });
    for (stream, name) in tracks[1..].iter().zip(&names) {
        assert_eq!(stream["tags"]["handler_name"], *name);
    }
    if apps {
        assert_eq!(
            &names[..4],
            ["Recording mix", "Game", "Microphone", "Chat0"]
        );
        assert_eq!(names[10], "Chat7");
    }
    assert_eq!(tracks[0]["codec_name"], format.codec());
    assert_eq!(tracks[0]["width"], settings.width);
    assert_eq!(tracks[0]["height"], settings.height);
    if format.hdr() {
        assert_eq!(tracks[0]["color_transfer"], "smpte2084");
        assert_eq!(tracks[0]["color_primaries"], "bt2020");
        assert_eq!(tracks[0]["color_space"], "bt2020nc");
        assert_eq!(tracks[0]["pix_fmt"], "yuv420p10le");
    } else {
        assert_eq!(tracks[0]["color_transfer"], "bt709");
        assert_eq!(tracks[0]["color_primaries"], "bt709");
        assert_eq!(tracks[0]["color_space"], "bt709");
    }
    check_audio(&tools, &path, tracks)?;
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
        if format.hdr() && cfg!(target_arch = "aarch64") {
            // ffmpeg expands limited-range Y back to full-range gray.
            ensure!(
                row[30].abs_diff(48) < 9 && row[280].abs_diff(192) < 9,
                "Unexpected HDR levels after range conversion: {}, {}",
                row[30],
                row[280]
            );
        }
    }
    eprintln!(
        "{format:?} {encoder} recovered and decoded with {} audio tracks",
        names.len()
    );
    Ok(())
}

#[test]
fn h264_software_segments_round_trip() -> Result<()> {
    round_trip(VideoFormat::H264, "software")
}

#[test]
fn h264_videotoolbox_segments_round_trip() -> Result<()> {
    round_trip(VideoFormat::H264, "videotoolbox")
}

#[test]
fn hevc_software_segments_round_trip() -> Result<()> {
    round_trip(VideoFormat::Hevc, "software")
}

#[test]
fn hevc_videotoolbox_segments_round_trip() -> Result<()> {
    round_trip(VideoFormat::Hevc, "videotoolbox")
}

#[test]
fn hevc_hdr_software_segments_round_trip() -> Result<()> {
    round_trip(VideoFormat::HevcHdr, "software")
}

#[cfg(target_arch = "aarch64")]
#[test]
fn hevc_hdr_videotoolbox_segments_round_trip() -> Result<()> {
    round_trip(VideoFormat::HevcHdr, "videotoolbox")
}

#[test]
fn av1_software_segments_round_trip() -> Result<()> {
    round_trip(VideoFormat::Av1, "software")
}

#[test]
fn av1_hdr_software_segments_round_trip() -> Result<()> {
    round_trip(VideoFormat::Av1Hdr, "software")
}
