use super::*;
use anyhow::Context;
use cpal::{
    FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};

pub(super) fn open(sink: Sink) -> Result<(u32, Stream)> {
    let output = cpal::default_host()
        .default_output_device()
        .context("No playback device")?;
    let format = output.default_output_config()?;
    let config = format.config();
    let stream = match format.sample_format() {
        SampleFormat::F32 => stream::<f32>(&output, &config, sink),
        SampleFormat::I16 => stream::<i16>(&output, &config, sink),
        SampleFormat::U16 => stream::<u16>(&output, &config, sink),
        other => anyhow::bail!("Unsupported playback format {other}"),
    }?;
    stream.play()?;
    Ok((config.sample_rate.0, stream))
}

fn stream<T: SizedSample + FromSample<f32>>(
    output: &cpal::Device,
    config: &StreamConfig,
    mut sink: Sink,
) -> Result<Stream> {
    let channels = usize::from(config.channels);
    let hz = config.sample_rate.0;
    let state = sink.state.clone();
    Ok(output.build_output_stream(
        config,
        move |out: &mut [T], _| {
            out.fill(T::EQUILIBRIUM);
            sink.render(hz, out.len() / channels, |i, [l, r]| {
                out[i * channels] = T::from_sample(if channels == 1 { (l + r) * 0.5 } else { l });
                if channels > 1 {
                    out[i * channels + 1] = T::from_sample(r);
                }
            });
        },
        move |_| state.failed.store(true, Ordering::Release),
        None,
    )?)
}
