use crate::{Dashboard, Store, features::library::timestamp, platform::player::Player};
use anyhow::Result;
use slint::{ComponentHandle, Image};

impl Player {
    pub fn tick(&mut self, ui: &Dashboard) -> Result<()> {
        if let Some(image) = self.frame()? {
            let store = ui.global::<Store>();
            store.set_playback_frame(image);
            store.set_playback_has_audio(self.has_audio());
            ui.set_playback_ready(true);
        }
        let duration = self.duration();
        if duration > 0. {
            let position = self.position();
            ui.set_clip_duration(duration as f32);
            ui.set_play_position((position / duration).clamp(0., 1.) as f32);
            ui.set_time_label(
                format!(
                    "{} / {}",
                    timestamp(position as u64),
                    timestamp(duration as u64)
                )
                .into(),
            );
        }
        ui.set_playing(self.playing());
        Ok(())
    }

    pub fn hide(&self, ui: &Dashboard) {
        ui.global::<Store>().set_playback_frame(Image::default());
    }
}
