use super::{Prepared, audio};
use crate::capture::unix::encoding::{self, EncoderCommand};
use anyhow::{Result, ensure};
use clipp_protocol::{Settings, VideoFormat};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

// Keep the stream mapping for native tests that stall before FFmpeg
// reports an error. Production captures only need error diagnostics.
const LOG_LEVEL: &str = if cfg!(test) { "verbose" } else { "error" };

pub(in crate::capture) fn candidates(s: &Settings) -> Vec<&str> {
    match s.encoder.as_str() {
        "auto" if s.encoding.unwrap_or_default().format.codec() == "av1" => vec!["software"],
        "auto" => vec!["videotoolbox", "software"],
        other => vec![other],
    }
}

fn compressed_input(cmd: &mut Command, format: VideoFormat, fps: u32) {
    // Annex B has no timestamps. FFmpeg schedules the demuxers before the
    // output bitstream filter runs. Give it a live video clock here or it
    // will stop reading PCM while it waits for a video DTS until EOF.
    cmd.args([
        "-use_wallclock_as_timestamps",
        "1",
        "-probesize",
        "32",
        "-fpsprobesize",
        "0",
        "-framerate",
        &fps.to_string(),
        "-f",
        format.codec(),
        "-i",
        "pipe:0",
    ]);
}

fn remux(cmd: &mut Command, format: VideoFormat, fps: u32) {
    // Annex B carries parameter sets and access units but no packet times.
    // VideoToolbox emits a fixed cadence with reordering disabled.
    cmd.args([
        "-c:v",
        "copy",
        "-bsf:v",
        &format!("setts=pts=N/TB/{fps}:dts=N/TB/{fps}:duration=1/TB/{fps}"),
    ]);
    encoding::segments(cmd, format);
}

pub(in crate::capture) fn command(
    ffmpeg: &Path,
    prepared: &Prepared,
    s: &Settings,
    name: &str,
    game: Option<PathBuf>,
) -> Result<EncoderCommand> {
    let mut cmd = encoding::command(ffmpeg, LOG_LEVEL);
    let params = s.encoding.unwrap_or_default();
    let format = params.format;
    let hardware = match name {
        "videotoolbox" => {
            ensure!(
                format.codec() != "av1",
                "AV1 requires Automatic or Software encoding"
            );
            true
        }
        "software" => false,
        _ => anyhow::bail!("Choose Automatic, VideoToolbox or Software on macOS"),
    };
    prepared.video.encode(hardware)?;
    if hardware {
        compressed_input(&mut cmd, format, s.fps);
    } else {
        encoding::raw_video(
            &mut cmd,
            if format.hdr() { "p010le" } else { "nv12" },
            s.width,
            s.height,
            s,
        );
    }
    let tracks = audio::configure(&mut cmd, &prepared.video, s, game)?;
    if format.codec() == "hevc" {
        cmd.args(["-tag:v", "hvc1"]);
    }
    if hardware {
        remux(&mut cmd, format, s.fps);
    } else {
        encoding::software(&mut cmd, format, params.performance);
        // Raw NV12/P010 loses the source attachment dictionary in transit.
        // Tag the filtered frames as well as the output stream: otherwise
        // the encoder can publish a 10-bit movie with no PQ transfer tag.
        let filter = if format.hdr() {
            "format=yuv420p10le,setsar=1,setparams=range=tv:color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc"
        } else {
            "format=yuv420p,setsar=1,setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709"
        };
        encoding::output(&mut cmd, s, filter);
    }
    Ok(EncoderCommand {
        cmd,
        audio: tracks,
        compressed: hardware,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipp_protocol::Encoding;
    use std::fs;

    #[test]
    fn annex_b_remux_keeps_exact_segment_boundaries_without_hardware() -> Result<()> {
        let ffmpeg = clipp_protocol::media::media_dir()?.join("ffmpeg");
        for (format, fps) in [(VideoFormat::H264, 1), (VideoFormat::Hevc, 29)] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("input");
            let mut generate = Command::new(&ffmpeg);
            generate.args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("color=size=320x180:rate={fps}:duration=3"),
            ]);
            encoding::software(&mut generate, format, true);
            let output = generate
                .args([
                    "-threads",
                    "1",
                    "-g",
                    &fps.to_string(),
                    "-bf",
                    "0",
                    "-f",
                    format.codec(),
                ])
                .arg(&path)
                .output()?;
            ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut cmd = encoding::command(&ffmpeg, LOG_LEVEL);
            compressed_input(&mut cmd, format, fps);
            cmd.args(["-map", "0:v:0", "-an"]);
            if format.codec() == "hevc" {
                cmd.args(["-tag:v", "hvc1"]);
            }
            remux(&mut cmd, format, fps);
            let mux = cmd
                .current_dir(dir.path())
                .stdin(fs::File::open(path)?)
                .output()?;
            ensure!(
                mux.status.success(),
                "{}",
                String::from_utf8_lossy(&mux.stderr)
            );
            let list = fs::read_to_string(dir.path().join("live.m3u8"))?;
            let durations: Vec<f64> = list
                .lines()
                .filter_map(|s| s.strip_prefix("#EXTINF:"))
                .map(|s| s.trim_end_matches(',').parse())
                .collect::<Result<_, _>>()?;
            assert_eq!(durations.len(), 3, "{list}");
            assert!(durations.iter().all(|n| (n - 1.).abs() < 0.001), "{list}");
        }
        Ok(())
    }

    #[test]
    fn only_automatic_retries_in_software() {
        let mut s = Settings::default();
        assert_eq!(candidates(&s), ["videotoolbox", "software"]);
        for format in [VideoFormat::Av1, VideoFormat::Av1Hdr] {
            s.encoding = Some(Encoding {
                format,
                ..Default::default()
            });
            assert_eq!(candidates(&s), ["software"]);
        }
        s.encoder = "videotoolbox".into();
        assert_eq!(candidates(&s), ["videotoolbox"]);
    }
}
