//! Refresh application audio independently of the more frequent video samples.
use super::{Encoder, Selector, games::tracking::Detector};
use clipp_protocol::{APPLICATION_AUDIO, Settings};
use std::time::{Duration, Instant};

pub(super) struct GameAudio {
    next: Option<Instant>,
}

impl GameAudio {
    pub(super) fn new(settings: &Settings) -> Self {
        let follow = settings.desktop_audio == APPLICATION_AUDIO
            && settings
                .preferences
                .as_ref()
                .is_some_and(|p| p.game_volume.is_some())
            && Encoder::needs_game_lookup(settings);
        Self {
            next: follow.then(Instant::now),
        }
    }

    pub(super) fn update(
        &mut self,
        detector: &mut Detector,
        selector: Selector,
        encoder: &Encoder,
    ) {
        if let Some(next) = &mut self.next
            && Instant::now() >= *next
        {
            let game = detector.status_game(Some(selector)).map(|(path, _)| path);
            encoder.set_audio_game(game);
            *next = Instant::now() + Duration::from_secs(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_selected_game_track_follows_game_changes() {
        let mut settings = Settings {
            target: "display:0".into(),
            desktop_audio: APPLICATION_AUDIO.into(),
            ..Default::default()
        };
        assert!(GameAudio::new(&settings).next.is_none());
        settings.preferences = Some(clipp_protocol::Preferences {
            game_volume: Some(0),
            ..Default::default()
        });
        assert!(GameAudio::new(&settings).next.is_some());
        settings.target = clipp_protocol::AUTO_GAME.into();
        assert_eq!(
            GameAudio::new(&settings).next.is_some(),
            cfg!(not(target_os = "macos"))
        );
        settings.target = "display:0".into();
        settings.desktop_audio = "default".into();
        assert!(GameAudio::new(&settings).next.is_none());
    }
}
