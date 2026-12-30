use super::{Prepared, audio};
use crate::capture::unix::encoding::{self, EncoderCommand};
use anyhow::{Result, ensure};
use clipp_protocol::Settings;
use std::path::Path;

pub(in crate::capture) fn candidates(settings: &Settings) -> Vec<&str> {
    if settings.encoder != "auto" {
        return vec![&settings.encoder];
    }
    let mut encoders = Vec::new();
    if Path::new("/dev/nvidiactl").exists() {
        encoders.push("nvenc")
    }
    if render_node().is_some() {
        encoders.push("vaapi")
    }
    encoders.push("software");
    encoders
}

fn render_node() -> Option<String> {
    (128..144)
        .map(|id| format!("/dev/dri/renderD{id}"))
        .find(|node| Path::new(node).exists())
}

pub(in crate::capture) fn command(
    ffmpeg: &Path,
    prepared: &Prepared,
    s: &Settings,
    name: &str,
    game: Option<std::path::PathBuf>,
) -> Result<EncoderCommand> {
    let frame = prepared.video.snapshot();
    let encoding = s.encoding.unwrap_or_default();
    let format = encoding.format;
    ensure!(
        !format.hdr(),
        "This Linux source provides SDR video. Choose an SDR format"
    );
    let mut cmd = encoding::command(ffmpeg, "error");
    if name == "vaapi" {
        let node =
            render_node().ok_or_else(|| anyhow::anyhow!("No VA-API render node available"))?;
        cmd.args(["-vaapi_device", &node]);
    }
    encoding::raw_video(&mut cmd, "bgr0", frame.width, frame.height, s);
    *prepared.audio.game.lock().unwrap() = game;
    let tracks = audio::configure(&mut cmd, s, &prepared.audio)?;
    let mut filter = format!(
        "scale={}:{}:force_original_aspect_ratio=decrease:force_divisible_by=2:out_color_matrix=bt709,pad={}:{}:(ow-iw)/2:(oh-ih)/2,setsar=1",
        s.width, s.height, s.width, s.height
    );
    let fast = encoding.performance;
    match name {
        "nvenc" => {
            filter.push_str(",format=nv12");
            cmd.args([
                "-c:v",
                &format!("{}_nvenc", format.codec()),
                "-preset",
                if fast { "p1" } else { "p4" },
                "-tune",
                "ll",
            ]);
        }
        "vaapi" => {
            filter.push_str(",format=nv12,hwupload");
            cmd.args(["-c:v", &format!("{}_vaapi", format.codec())]);
        }
        "software" => {
            filter.push_str(",format=yuv420p");
            encoding::software(&mut cmd, format, fast);
        }
        _ => anyhow::bail!("Choose Automatic, NVENC, VA-API or Software on Linux"),
    }
    encoding::output(&mut cmd, s, &filter);
    Ok(EncoderCommand {
        cmd,
        audio: tracks,
        compressed: false,
    })
}
