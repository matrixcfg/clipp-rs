use crate::platform::{PlaybackView, playback_view::set_position, player::Player};
use anyhow::Result;
use slint::Image;

impl Player {
    pub fn tick(&mut self, ui: &impl PlaybackView) -> Result<()> {
        let store = ui.playback();
        if let Some(image) = self.frame()? {
            store.set_playback_frame(image);
            store.set_playback_has_audio(self.has_audio());
            store.set_playback_ready(true);
        }
        set_position(&store, self.position(), self.duration());
        store.set_playing(self.playing());
        Ok(())
    }

    pub fn hide(&self, ui: &impl PlaybackView) {
        ui.playback().set_playback_frame(Image::default());
    }
}
