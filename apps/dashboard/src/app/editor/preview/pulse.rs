use super::*;
use gst::prelude::*;

pub(super) struct Stream(gst::Pipeline);

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

pub(super) fn open(mut sink: Sink) -> Result<(u32, Stream)> {
    let pipeline = gst::Pipeline::new();
    let state = sink.state.clone();
    pipeline.bus().unwrap().set_sync_handler(move |_, message| {
        if matches!(message.view(), gst::MessageView::Error(_)) {
            state.failed.store(true, Ordering::Release);
        }
        gst::BusSyncReply::Drop
    });
    let caps = gst::Caps::builder("audio/x-raw")
        .field("format", "F32LE")
        .field("layout", "interleaved")
        .field("rate", 48000i32)
        .field("channels", 2i32)
        .build();
    let source = gst_app::AppSrc::builder()
        .caps(&caps)
        .format(gst::Format::Time)
        .is_live(true)
        .do_timestamp(true)
        .callbacks(
            gst_app::AppSrcCallbacks::builder()
                .need_data(move |src, _| {
                    let mut samples = vec![0u8; 480 * 8];
                    sink.render(48000, 480, |i, [l, r]| {
                        samples[i * 8..i * 8 + 4].copy_from_slice(&l.to_le_bytes());
                        samples[i * 8 + 4..i * 8 + 8].copy_from_slice(&r.to_le_bytes());
                    });
                    let _ = src.push_buffer(gst::Buffer::from_mut_slice(samples));
                })
                .build(),
        )
        .build();
    let output = gst::ElementFactory::make("pulsesink")
        .property("sync", false)
        .property("buffer-time", 30000i64)
        .property("latency-time", 10000i64)
        .build()?;
    pipeline.add_many([source.upcast_ref::<gst::Element>(), &output])?;
    source.link(&output)?;
    let stream = Stream(pipeline);
    stream.0.set_state(gst::State::Playing)?;
    Ok((48000, stream))
}
