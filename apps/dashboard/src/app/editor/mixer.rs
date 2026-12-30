use super::{
    App, Dashboard, Editor, Info, Store, audio_selection, message,
    preview::{Controls, Preview},
};
use crate::Fader;
use clipp_protocol::EditAudio;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::time::Instant;

pub(super) fn reset(editor: &Editor, info: &Info) {
    editor.set_track_count(info.audio.len() as i32);
    editor.set_adjusted(false);
    if info.audio.is_empty() {
        editor.set_faders(Default::default());
        return;
    }
    let mix = &info.mix;
    let labels = std::iter::once(("Master", false))
        .chain(mix.system.map(|_| ("System audio", false)))
        .chain(
            mix.sources
                .iter()
                .zip(info.audio.iter().skip(1))
                .map(|(s, (_, name))| (name.as_str(), s.grouped)),
        );
    let rows = labels
        .zip(mix.levels())
        .map(|((name, grouped), level)| Fader {
            name: name.into(),
            level: i32::from(level),
            muted: false,
            grouped,
            locked: level == 0 || (grouped && mix.system == Some(0)),
        })
        .collect::<Vec<_>>();
    editor.set_faders(ModelRc::new(VecModel::from(rows)));
    show_tracks(editor, info, editor.get_track());
}

// Display the system bus and its children together without changing stream
// order on the wire. A solo selection shows only the controls it uses.
pub(super) fn show_tracks(editor: &Editor, info: &Info, index: i32) {
    let Some(selection) = audio_selection(index, info.audio.len()) else {
        editor.set_visible_faders(Default::default());
        return;
    };
    let solo = match selection {
        EditAudio::Track(i) => usize::from(i),
        EditAudio::All => 0,
    };
    let mut rows = vec![0];
    let bus = usize::from(info.mix.system.is_some());
    for grouped in [true, false] {
        for (i, s) in info.mix.sources.iter().enumerate() {
            if s.grouped == grouped && (solo == 0 || solo == i + 1) {
                if grouped && rows.len() == 1 {
                    rows.push(1);
                }
                rows.push((i + 1 + bus) as i32);
            }
        }
    }
    // Keep an active drag alive when the player switches to mixed preview.
    if !editor.get_visible_faders().iter().eq(rows.iter().copied()) {
        editor.set_visible_faders(ModelRc::new(VecModel::from(rows)));
    }
}

pub(super) fn levels(editor: &Editor) -> Vec<u8> {
    editor
        .get_faders()
        .iter()
        .map(|row| if row.muted { 0 } else { row.level as u8 })
        .collect()
}

// The native player can handle any single unmodified stream. Otherwise
// silence it before starting a separate, clocked PCM preview.
pub(super) fn route(editor: &Editor, info: &Info, index: i32) -> Option<Vec<(usize, f32)>> {
    let track = match audio_selection(index, info.audio.len())? {
        EditAudio::Track(i) => usize::from(i),
        EditAudio::All => 0,
    };
    let route = info.mix.route(&levels(editor), track).ok()?;
    (route.as_slice() != [(track, 1.)]).then_some(route)
}

impl App {
    pub(super) fn adjust(&mut self, ui: &Dashboard, change: Option<(i32, Option<i32>)>) {
        let Some(edit) = &mut self.editor else { return };
        let Some(info) = &edit.info else { return };
        let editor = ui.global::<Editor>();
        let index = editor.get_track();
        let was_custom = route(&editor, info, index).is_some();
        if let Some((i, value)) = change {
            let rows = editor.get_faders();
            let Some(mut row) = rows.row_data(i as usize) else {
                return;
            };
            if row.locked {
                return;
            }
            if let Some(level) = value {
                row.level = level.clamp(0, 200);
                row.muted = false;
            } else {
                row.muted = !row.muted;
            }
            rows.set_row_data(i as usize, row);
            editor.set_adjusted(levels(&editor) != info.mix.levels());
        } else {
            reset(&editor, info);
        }
        if was_custom != route(&editor, info, index).is_some() {
            self.listen(ui, index);
        }
        self.tick_mix(ui);
    }

    pub(in crate::app) fn tick_mix(&mut self, ui: &Dashboard) {
        let (Some(edit), Some(player), Some(clip)) =
            (&mut self.editor, &self.player, &self.selected)
        else {
            return;
        };
        let Some(info) = &edit.info else { return };
        let editor = ui.global::<Editor>();
        let Some(route) = route(&editor, info, editor.get_track()).filter(|_| {
            ui.get_playback_ready()
                && player.playing()
                && !player.seeking()
                && edit.range.cursor < edit.range.end
        }) else {
            edit.preview = None;
            return;
        };
        let tracks = if info.mix.sources.is_empty() {
            vec![route[0].0]
        } else {
            (0..info.audio.len()).collect()
        };
        let store = ui.global::<Store>();
        let rate = store.get_playback_rate().clamp(0.25, 2.);
        let controls = Controls {
            position: edit.range.cursor,
            updated: Instant::now(),
            weights: tracks
                .iter()
                .map(|index| {
                    route
                        .iter()
                        .find(|(i, _)| i == index)
                        .map_or(0., |(_, gain)| *gain)
                })
                .collect(),
            volume: if ui.get_muted() {
                0.
            } else {
                store.get_playback_volume() as f32 / 100.
            },
        };
        if let Some(preview) = &edit.preview
            && preview.sync(&tracks, rate, edit.range.end, &controls)
        {
            if preview.failed() {
                edit.preview = None;
                let _ = player.pause();
                message(
                    ui,
                    "Couldn’t preview the mix. Check the playback device and try again.",
                );
            }
            return;
        }
        edit.preview = None;
        match Preview::start(&clip.path, tracks, rate, edit.range.end, controls) {
            Ok(preview) => edit.preview = Some(preview),
            Err(error) => {
                let _ = player.pause();
                message(ui, error.to_string());
            }
        }
    }
}
