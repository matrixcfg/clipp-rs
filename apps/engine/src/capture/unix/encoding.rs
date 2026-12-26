//! Shared FFmpeg input clock, software encoders and one-second replay segments.
use clipp_protocol::{Settings, VideoFormat};
use std::{path::Path, process::Command};

pub(in crate::capture) fn command(ffmpeg: &Path) -> Command {
    let mut cmd = clipp_protocol::media::media_command(ffmpeg);
    // Keep the stream mapping for native tests that stall before FFmpeg
    // reports an error. Production captures only need error diagnostics.
    let level = if cfg!(all(test, target_os = "macos")) {
        "verbose"
    } else {
        "error"
    };
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        level,
        "-nostats",
        "-stats_period",
        "0.1",
        "-progress",
        "pipe:2",
    ]);
    cmd
}

pub(in crate::capture) fn raw_video(
    cmd: &mut Command,
    pixel_format: &str,
    width: u32,
    height: u32,
    s: &Settings,
) {
    let fps = s.fps.to_string();
    // The engine supplies the raw layout and cadence. Waiting for several
    // frames to probe them can exhaust the startup deadline at low FPS.
    cmd.args([
        "-probesize",
        "32",
        "-fpsprobesize",
        "0",
        "-use_wallclock_as_timestamps",
        "1",
        "-f",
        "rawvideo",
        "-pixel_format",
        pixel_format,
        "-video_size",
        &format!("{}x{}", width, height),
        "-framerate",
        &fps,
        "-i",
        "pipe:0",
    ]);
}

pub(in crate::capture) fn software(cmd: &mut Command, format: VideoFormat, fast: bool) {
    if format.codec() == "av1" {
        cmd.args([
            "-c:v",
            "libaom-av1",
            "-usage",
            "realtime",
            "-cpu-used",
            if fast { "8" } else { "7" },
            "-lag-in-frames",
            "0",
        ]);
    } else {
        cmd.args([
            "-c:v",
            if format == VideoFormat::H264 {
                "libx264"
            } else {
                "libx265"
            },
            "-preset",
            if fast { "ultrafast" } else { "veryfast" },
            "-tune",
            "zerolatency",
            "-sc_threshold",
            "0",
        ]);
    }
}

pub(in crate::capture) fn output(cmd: &mut Command, s: &Settings, filter: &str) {
    let format = s.encoding.unwrap_or_default().format;
    let fps = s.fps.to_string();
    cmd.args([
        "-fps_mode",
        "cfr",
        "-vf",
        filter,
        "-b:v",
        &format!("{}k", s.bitrate_kbps),
        "-g",
        &fps,
        "-bf",
        "0",
        "-force_key_frames",
        "expr:gte(t,n_forced)",
        "-colorspace",
        if format.hdr() { "bt2020nc" } else { "bt709" },
        "-color_primaries",
        if format.hdr() { "bt2020" } else { "bt709" },
        "-color_trc",
        if format.hdr() { "smpte2084" } else { "bt709" },
    ]);
    segments(cmd, format);
}

pub(in crate::capture) fn segments(cmd: &mut Command, format: VideoFormat) {
    cmd.args([
        "-f",
        "hls",
        "-hls_time",
        "1",
        "-hls_list_size",
        "3",
        "-hls_flags",
        "temp_file+independent_segments",
    ]);
    // The common spool watches for completed, atomically renamed segments.
    // It owns pruning and final MP4 remuxing, including pending save recovery.
    if format == VideoFormat::H264 {
        cmd.args(["-hls_segment_filename", "p%09d.ts"]);
    } else {
        cmd.args([
            "-hls_segment_type",
            "fmp4",
            "-hls_fmp4_init_filename",
            "init.mp4",
            "-hls_segment_filename",
            "p%09d.m4s",
        ]);
    }
    cmd.arg("live.m3u8");
}
