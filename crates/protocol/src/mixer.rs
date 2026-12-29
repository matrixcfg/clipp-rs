//! Clip-local faders. Track 0 is the finished mix. Only ClippRS layouts
//! identify the remaining streams as independent sources.
use crate::MAX_AUDIO_TRACKS;
use serde::{Deserialize, Serialize};

pub fn valid_track_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.chars().count() <= 48
        && !name.contains(['/', '\\', ':'])
        && !name.contains(char::is_control)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedMix {
    /// Only game and individual application tracks share this parent.
    pub system: Option<u8>,
    pub sources: Vec<Source>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub level: u8,
    pub grouped: bool,
    /// False for audio whose recorded gain is already in the samples.
    pub pre_fader: bool,
}

impl RecordedMix {
    pub fn valid(&self, count: usize) -> bool {
        (2..=MAX_AUDIO_TRACKS).contains(&count)
            && self.sources.len() + 1 == count
            && self.system.is_some() == self.sources.iter().any(|s| s.grouped)
            && self.system.is_none_or(|v| v <= 200)
            && self.sources.iter().all(|s| s.level <= 200)
    }

    pub fn read(tag: Option<&str>, count: usize, first: &str) -> Self {
        if first != "Recording mix" || !(2..=MAX_AUDIO_TRACKS).contains(&count) {
            return Self::default();
        }
        if let Some(tag) = tag
            && let Ok(mix) = serde_json::from_str::<Self>(tag)
            && mix.valid(count)
        {
            return mix;
        }
        Self {
            system: None,
            sources: vec![
                Source {
                    level: 100,
                    grouped: false,
                    pre_fader: false
                };
                count - 1
            ],
        }
    }

    /// The wire order is master, optional system bus, then sources in stream order.
    pub fn levels(&self) -> Vec<u8> {
        std::iter::once(100)
            .chain(self.system)
            .chain(self.sources.iter().map(|s| s.level))
            .collect()
    }

    fn source_level(&self, levels: &[u8], i: usize) -> f32 {
        let group = if self.sources[i].grouped {
            levels[1]
        } else {
            100
        };
        f32::from(levels[levels.len() - self.sources.len() + i]) * f32::from(group) / 10000.
    }

    /// For an unmodified balance, use the actual full mix, even when changing
    /// the master. Rebuilding it from separately encoded AAC is not lossless.
    pub fn route(&self, levels: &[u8], track: usize) -> Result<Vec<(usize, f32)>, &'static str> {
        let recorded = self.levels();
        if levels.len() != recorded.len() || levels.iter().any(|&v| v > 200) {
            return Err("Invalid mixer levels");
        }
        let master = f32::from(levels[0]) / 100.;
        if self.sources.is_empty() || (track == 0 && recorded[1..] == levels[1..]) {
            return Ok(vec![(track, master)]);
        }
        if track > self.sources.len() {
            return Err("Invalid mixer track");
        }
        Ok(self
            .sources
            .iter()
            .enumerate()
            .filter(|(i, _)| track == 0 || track == i + 1)
            .map(|(i, source)| {
                let base = self.source_level(&recorded, i);
                let gain = if base == 0. {
                    0.
                } else {
                    master * self.source_level(levels, i) / if source.pre_fader { 1. } else { base }
                };
                (i + 1, gain)
            })
            .collect())
    }

    /// Adjusted all-track exports bake the gain (including mute) into each
    /// retained stream. Its new baseline must not be applied a second time.
    pub fn baked(&self, levels: &[u8]) -> Self {
        let mut mix = self.clone();
        if mix.system.is_some() {
            mix.system = Some(levels[1]);
        }
        for (s, &value) in mix
            .sources
            .iter_mut()
            .zip(&levels[levels.len() - self.sources.len()..])
        {
            s.level = if levels[0] == 0 { 0 } else { value };
            s.pre_fader = false;
        }
        mix
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn original_mix_and_independent_faders_never_overlap() {
        let mix = RecordedMix {
            system: Some(50),
            sources: vec![
                Source {
                    level: 70,
                    grouped: true,
                    pre_fader: true,
                },
                Source {
                    level: 80,
                    grouped: false,
                    pre_fader: false,
                },
                Source {
                    level: 0,
                    grouped: true,
                    pre_fader: true,
                },
            ],
        };
        assert_eq!(mix.levels(), [100, 50, 70, 80, 0]);
        assert_eq!(mix.route(&mix.levels(), 0).unwrap(), [(0, 1.)]);
        assert_eq!(mix.route(&mix.levels(), 1).unwrap(), [(1, 0.35)]);
        assert_eq!(
            mix.route(&[200, 50, 100, 40, 200], 0).unwrap(),
            [(1, 1.), (2, 1.), (3, 0.)]
        );
        assert_eq!(
            mix.route(&[100, 0, 100, 80, 0], 0).unwrap(),
            [(1, 0.), (2, 1.), (3, 0.)]
        );
        assert!(mix.route(&[100], 0).is_err());
        assert!(mix.route(&[201, 50, 70, 80, 0], 0).is_err());
        let baked = mix.baked(&[100, 100, 70, 0, 0]);
        assert_eq!(baked.route(&baked.levels(), 1).unwrap(), [(1, 1.)]);
        assert_eq!(
            baked.route(&[100, 100, 140, 200, 0], 0).unwrap(),
            [(1, 2.), (2, 0.), (3, 0.)]
        );
    }

    #[test]
    fn legacy_tracks_are_relative_and_unrelated_tracks_are_never_summed() {
        for tag in [None, Some("{}"), Some(r#"{"system":null,"sources":[]}"#)] {
            let legacy = RecordedMix::read(tag, 3, "Recording mix");
            assert_eq!(legacy.levels(), [100, 100, 100]);
            assert_eq!(legacy.route(&[100, 50, 0], 0).unwrap(), [(1, 0.5), (2, 0.)]);
        }
        for (count, name) in [(1, "Recording mix"), (3, "Commentary")] {
            let mixed = RecordedMix::read(None, count, name);
            assert_eq!(mixed.levels(), [100]);
            assert_eq!(mixed.route(&[125], 0).unwrap(), [(0, 1.25)]);
        }
    }
}
