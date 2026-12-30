use super::App;
use crate::{Dashboard, Store, features::library::timestamp, platform::player::Player};
use anyhow::Result;
use slint::{ComponentHandle, TimerMode};
use std::time::Duration;

#[cfg(test)]
mod tests;

// Both player windows update their own audio state. Only the dashboard persists it.
impl Player {
    pub(super) fn change_volume(&self, store: &Store, volume: u8) -> Result<()> {
        if store.get_playback_volume() != i32::from(volume) {
            self.set_volume(volume)?;
        }
        if volume > 0 && store.get_muted() {
            self.set_muted(false)?;
            store.set_muted(false);
        }
        store.set_playback_volume(i32::from(volume));
        Ok(())
    }

    pub(super) fn toggle_mute(&self, store: &Store, last_audible: u8) -> Result<()> {
        if store.get_playback_volume() == 0 {
            return self.change_volume(store, last_audible);
        }
        let muted = !store.get_muted();
        self.set_muted(muted)?;
        store.set_muted(muted);
        Ok(())
    }
}

impl App {
    pub(super) fn start_player(
        &mut self,
        ui: &Dashboard,
        start: Option<crate::platform::PreviewPosition>,
    ) {
        self.clear_player(ui);
        let Some(clip) = &self.selected else { return };
        if clip.kind == "screenshot" {
            return;
        }
        // Both backends autoplay. Keep a retry silent until the editor restores its track.
        let editing = self.editor.is_some();
        let muted = editing
            || ui.global::<crate::Store>().get_start_clips_muted()
            || start.is_some_and(|position| position.muted);
        let progress = start.map(|position| position.progress);
        let volume = ui.global::<crate::Store>().get_playback_volume() as u8;
        match Player::open(ui, &clip.path, &mut self.media, progress, muted, volume) {
            Ok(player) => {
                self.player = Some(player);
                if editing {
                    self.begin_editor_retry();
                } else {
                    ui.set_muted(muted);
                }
            }
            Err(error) => {
                ui.set_playback_error(format!("{error:#}").into());
                return;
            }
        }
        self.player_interval(ui, if editing { 25 } else { 125 });
    }

    pub(super) fn player_interval(&self, ui: &Dashboard, millis: u64) {
        let weak = ui.as_weak();
        self.player_timer.start(
            TimerMode::Repeated,
            Duration::from_millis(millis),
            move || {
                if let Some(ui) = weak.upgrade() {
                    ui.invoke_dispatch();
                }
            },
        );
    }

    pub(super) fn stop_player(&mut self, ui: &Dashboard) {
        crate::platform::frame::leave_player_fullscreen(ui);
        self.selected = None;
        ui.set_player_open(false);
        self.close_editor(ui);
        self.clear_player(ui);
        let store = ui.global::<crate::Store>();
        self.details.cancel();
        store.set_loading_image(false);
        store.set_selected_image(Default::default());
        store.set_selected_clip(Default::default());
    }

    fn clear_player(&mut self, ui: &Dashboard) {
        if let Some(edit) = &mut self.editor {
            edit.preview = None;
        }
        self.editor_retry = Default::default();
        if self.player.is_some() {
            self.save_playback_volume(ui);
        }
        ui.global::<crate::Store>().set_playback_rate(1.0);
        if let Some(player) = self.player.take() {
            player.hide(ui);
        }
        ui.set_playback_ready(false);
        ui.global::<crate::Store>().set_playback_has_audio(false);
        ui.set_playback_error("".into());
        ui.set_playing(false);
        // The editor can finish collecting filmstrip samples without a player.
        if self.editor.is_some() {
            return;
        }
        self.player_timer.stop();
        ui.set_muted(false);
        ui.set_play_position(0.0);
        let seconds = self
            .selected
            .as_ref()
            .map_or(0, |clip| clip.duration_ms / 1000);
        ui.set_time_label(format!("0:00 / {}", timestamp(seconds)).into());
    }

    pub(super) fn fail_player(&mut self, ui: &Dashboard, error: anyhow::Error) {
        self.clear_player(ui);
        ui.set_playback_error(format!("{error:#}").into());
    }

    pub(super) fn with_player(
        &mut self,
        ui: &Dashboard,
        action: impl FnOnce(&Player) -> Result<()>,
    ) {
        if ui.get_playback_ready()
            && let Some(player) = &self.player
            && let Err(error) = action(player)
        {
            self.fail_player(ui, error);
        }
    }

    pub(super) fn change_playback_volume(&mut self, ui: &Dashboard, volume: i32) {
        let volume = volume.clamp(0, 100) as u8;
        let store = ui.global::<crate::Store>();
        self.with_player(ui, |player| player.change_volume(&store, volume));
        if volume > 0 && store.get_playback_volume() == i32::from(volume) {
            self.last_audible_volume = volume;
        }
    }

    pub(super) fn save_playback_volume(&mut self, ui: &Dashboard) {
        let volume = ui.global::<crate::Store>().get_playback_volume() as u8;
        if let Some(base) = self.submitted_settings.as_ref().or(self.settings.as_ref())
            && base.playback_volume.is_some_and(|saved| saved != volume)
        {
            let mut next = base.clone();
            next.playback_volume = Some(volume);
            self.submit_settings(ui, next);
        }
    }

    pub(super) fn toggle_playback_mute(&mut self, ui: &Dashboard) {
        let store = ui.global::<Store>();
        let silent = store.get_playback_volume() == 0;
        let restore = self.last_audible_volume;
        self.with_player(ui, |player| player.toggle_mute(&store, restore));
        if silent {
            self.save_playback_volume(ui);
        }
    }

    pub(super) fn jump_mark(&mut self, ui: &Dashboard) {
        if let Some(&milliseconds) = self
            .selected
            .as_ref()
            .and_then(|clip| clip.bookmarks_ms.get(ui.get_mark_index() as usize))
        {
            self.with_player(ui, |player| {
                player.seek_seconds(milliseconds as f64 / 1000.0)
            });
        }
    }

    pub(super) fn tick_player(&mut self, ui: &Dashboard) {
        self.tick_editor(ui);
        let Some(player) = &mut self.player else {
            return;
        };
        if let Err(error) = player.tick(ui) {
            return self.fail_player(ui, error);
        }
        if !matches!(self.editor_retry, super::editor::Retry::Idle) {
            self.restore_editor_playback(ui);
        }
        self.tick_mix(ui);
    }
}
