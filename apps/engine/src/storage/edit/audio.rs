use super::super::video::{AudioInfo, VideoInfo};
use clipp_protocol::{ClipEdit, EditAudio, EditOutput, mixer::RecordedMix};

pub(super) fn complete(edit: &ClipEdit, input: &VideoInfo) -> bool {
    edit.start_us == 0 && edit.end_us == input.duration_ms * 1000 && edit.limit_mb.is_none()
}

pub(super) struct AudioPlan<'a> {
    pub muxer: &'static str,
    pub codec: &'static str,
    pub count: usize,
    pub tracks: &'a [AudioInfo],
    pub copy: bool,
    pub filters: Option<String>,
    pub metadata: Option<RecordedMix>,
}

impl<'a> AudioPlan<'a> {
    pub fn new(edit: &ClipEdit, input: &'a VideoInfo) -> Result<Self, String> {
        let (muxer, codec) = if let EditOutput::Audio { path } = &edit.output {
            if !matches!(edit.audio, Some(EditAudio::Track(_))) {
                return Err("Choose one audio track or the recording mix".into());
            }
            let ext = path.extension().unwrap_or_default().to_ascii_lowercase();
            match ext.to_str() {
                Some("wav") => ("wav", "pcm_s16le"),
                Some("flac") => ("flac", "flac"),
                Some("m4a") => ("ipod", "aac"),
                _ => return Err("Choose a WAV, FLAC or M4A file".into()),
            }
        } else {
            ("mp4", "aac")
        };
        let all = edit.audio == Some(EditAudio::All);
        let tracks = if all {
            input.audio_tracks.as_slice()
        } else {
            &[]
        };
        let count = if all {
            tracks.len()
        } else {
            usize::from(edit.audio.is_some())
        };
        let first = match edit.audio {
            Some(EditAudio::Track(i)) => usize::from(i),
            _ => 0,
        };
        if edit.audio.is_some() && (first >= input.audio_tracks.len() || count > 32) {
            return Err("Invalid audio track".into());
        }
        let mix = &input.mix;
        let recorded = mix.levels();
        let levels = if edit.levels.is_empty() {
            &recorded
        } else {
            &edit.levels
        };
        let adjusted = levels != &recorded;
        // An isolated track selected on its own must play at its recorded
        // level. Unchanged Keep all preserves the editable source samples.
        let filters = if edit.audio.is_some()
            && (adjusted || (first != 0 && !mix.sources.is_empty()))
        {
            let mut chains = Vec::new();
            for output in 0..count {
                let route = mix.route(levels, first + output)?;
                if count == 1 && route.as_slice() == [(first, 1.)] {
                    break;
                }
                let mut inputs = String::new();
                for (i, (track, gain)) in route.iter().enumerate() {
                    let label = format!("[s{output}_{i}]");
                    chains.push(format!(
                        "[0:a:{track}]aresample=48000:first_pts=0,aformat=channel_layouts=stereo:sample_fmts=fltp,volume={gain}{label}"
                    ));
                    inputs.push_str(&label);
                }
                // Same soft knee as the preview. No automatic normalization
                // or limiter makeup gain, including when a source is muted.
                let sum = if route.len() > 1 {
                    format!("amix=inputs={}:normalize=0,", route.len())
                } else {
                    String::new()
                };
                let pad = if muxer == "mp4" { "" } else { ",apad" };
                chains.push(format!("{inputs}{sum}aeval='if(lte(abs(val(ch)),0.9),val(ch),sgn(val(ch))*(0.9+0.07*tanh((abs(val(ch))-0.9)/0.07)))':c=stereo{pad}[out{output}]"));
            }
            (!chains.is_empty()).then(|| chains.join(";"))
        } else {
            None
        };
        let metadata = (all && !mix.sources.is_empty()).then(|| {
            if adjusted {
                mix.baked(levels)
            } else {
                mix.clone()
            }
        });
        // Never stream-copy a trim. Pre-roll before a keyframe can contain
        // audio the user explicitly removed.
        let copy = muxer == "mp4"
            && filters.is_none()
            && complete(edit, input)
            && input.aac
            && input
                .audio_tracks
                .iter()
                .skip(first)
                .take(count)
                .all(|t| t.stereo);
        Ok(Self {
            muxer,
            codec,
            count,
            tracks,
            copy,
            filters,
            metadata,
        })
    }
}
