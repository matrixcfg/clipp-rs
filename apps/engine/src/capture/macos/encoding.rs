use super::{Prepared, audio};
use crate::capture::unix::{audio::Track, encoding};
use anyhow::{Result, ensure};
use clipp_protocol::Settings;
use std::{
    path::{Path, PathBuf},
    process::Command,
};

pub(in crate::capture) fn candidates(s: &Settings) -> Vec<&str> {
    match s.encoder.as_str() {
        "auto" if s.encoding.unwrap_or_default().format.codec() == "av1" => vec!["software"],
        "auto" => vec!["videotoolbox", "software"],
        other => vec![other],
    }
}

pub(in crate::capture) fn command(
    ffmpeg: &Path,
    prepared: &Prepared,
    s: &Settings,
    name: &str,
    game: Option<PathBuf>,
) -> Result<(Command, Vec<Track>)> {
    let mut cmd = encoding::command(ffmpeg);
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
    let fps = s.fps.to_string();
    if hardware {
        cmd.args([
            "-fflags",
            "+genpts",
            "-probesize",
            "32",
            "-fpsprobesize",
            "0",
            "-framerate",
            &fps,
            "-f",
            format.codec(),
            "-i",
            "pipe:0",
        ]);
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
        // Annex B carries parameter sets and access units but no packet times.
        // VideoToolbox emits a fixed cadence with reordering disabled.
        cmd.args([
            "-c:v",
            "copy",
            "-bsf:v",
            &format!("setts=pts=N/TB/{fps}:dts=N/TB/{fps}:duration=1/TB/{fps}"),
        ]);
        encoding::segments(&mut cmd, format);
    } else {
        encoding::software(&mut cmd, format, params.performance);
        let filter = if format.hdr() {
            "format=yuv420p10le,setsar=1"
        } else {
            "format=yuv420p,setsar=1"
        };
        encoding::output(&mut cmd, s, filter);
    }
    Ok((cmd, tracks))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipp_protocol::{Encoding, VideoFormat};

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
