use super::{App, message};
use crate::{
    Dashboard, PresetField, PresetGroup, PresetItem, Store,
    features::settings,
    platform::{client::Job, dialogs},
};
use clipp_protocol::{Command, GameMode, GamePreset, Sources, executable_key};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::{cell::RefCell, path::PathBuf, rc::Rc};

type ApplyChoice = Box<dyn Fn(&mut GamePreset, usize)>;

struct Field {
    ui: PresetField,
    apply: ApplyChoice,
}

fn field<T: Clone + PartialEq + 'static>(
    label: &str,
    value: T,
    mut choices: Vec<(T, String)>,
    fallback: impl FnOnce(&T) -> String,
    apply: impl Fn(&mut GamePreset, T) + 'static,
) -> Field {
    let index = choices
        .iter()
        .position(|(v, _)| v == &value)
        .unwrap_or_else(|| {
            let name = fallback(&value);
            choices.push((value, name));
            choices.len() - 1
        });
    let (values, labels): (Vec<_>, Vec<SharedString>) =
        choices.into_iter().map(|(v, s)| (v, s.into())).unzip();
    Field {
        ui: PresetField {
            label: label.into(),
            options: ModelRc::new(VecModel::from(labels)),
            index: index as i32,
        },
        apply: Box::new(move |preset, i| {
            if let Some(v) = values.get(i) {
                apply(preset, v.clone());
            }
        }),
    }
}

fn override_field<T: Clone + PartialEq + 'static>(
    label: &str,
    value: Option<T>,
    values: impl IntoIterator<Item = T>,
    format: impl Fn(&T) -> String,
    set: impl Fn(&mut GamePreset, Option<T>) + 'static,
) -> Field {
    let choices = std::iter::once((None, "Use default".into()))
        .chain(values.into_iter().map(|v| {
            let s = format(&v);
            (Some(v), s)
        }))
        .collect();
    field(
        label,
        value,
        choices,
        |v| v.as_ref().map(format).unwrap_or_default(),
        set,
    )
}

fn audio_field(
    label: &str,
    value: &Option<String>,
    sources: &[clipp_protocol::Choice],
    set: impl Fn(&mut GamePreset, Option<String>) + 'static,
) -> Field {
    let values = std::iter::once((None, "Use default".into()))
        .chain(
            sources
                .iter()
                .map(|s| (Some(s.id.clone()), s.label.clone())),
        )
        .collect();
    field(
        label,
        value.clone(),
        values,
        |_| "Saved device (unavailable)".into(),
        set,
    )
}

pub(super) struct Editor {
    preset: GamePreset,
    fields: Vec<Vec<Field>>,
}

#[derive(Default)]
pub(super) struct Pending {
    count: usize,
    latest_save: Option<GamePreset>,
}

impl Editor {
    fn new(p: GamePreset, sources: &Sources, extended_replay: bool) -> Self {
        let flag = |v: &bool| if *v { "On".into() } else { "Off".into() };
        let level = |v: &u8| format!("{v}%");
        let levels = [0, 10, 25, 50, 75, 90, 100];
        let mode = field(
            "Recording mode",
            p.mode,
            vec![
                (GameMode::Clips, "Clips".into()),
                (GameMode::Session, "Full session".into()),
                (GameMode::Off, "Off".into()),
            ],
            |_| String::new(),
            |p, v| p.mode = v,
        );
        let recording = vec![
            mode,
            override_field(
                "Clip length",
                p.replay_seconds,
                settings::BUFFER
                    .into_iter()
                    .filter(|&s| extended_replay || s <= 300),
                |v| format!("{v} seconds"),
                |p, v| p.replay_seconds = v,
            ),
        ];
        let quality = vec![
            override_field(
                "Resolution",
                p.resolution,
                settings::SIZES.map(|(w, h)| [w, h]),
                |v| format!("{} × {}", v[0], v[1]),
                |p, v| p.resolution = v,
            ),
            override_field(
                "Frame rate",
                p.fps,
                settings::FPS,
                |v| format!("{v} FPS"),
                |p, v| p.fps = v,
            ),
            override_field(
                "Video bitrate",
                p.bitrate_kbps,
                settings::BITRATE,
                |v| format!("{} Mbps", *v as f64 / 1000.),
                |p, v| p.bitrate_kbps = v,
            ),
            override_field(
                "Encoder",
                p.encoder.clone(),
                crate::platform::ENCODERS.map(String::from),
                |v| settings::encoder_label(v),
                |p, v| p.encoder = v,
            ),
            override_field(
                "Record mouse cursor",
                p.capture_cursor,
                [true, false],
                flag,
                |p, v| p.capture_cursor = v,
            ),
        ];
        let audio = vec![
            audio_field(
                "System audio",
                &p.desktop_audio,
                &sources.desktop_audio,
                |p, v| p.desktop_audio = v,
            ),
            override_field(
                "System audio level",
                p.system_volume,
                levels,
                level,
                |p, v| p.system_volume = v,
            ),
            audio_field("Microphone", &p.microphone, &sources.microphones, |p, v| {
                p.microphone = v
            }),
            override_field("Microphone level", p.mic_volume, levels, level, |p, v| {
                p.mic_volume = v
            }),
            override_field(
                "Mono microphone",
                p.mono_mic,
                [true, false],
                flag,
                |p, v| p.mono_mic = v,
            ),
        ];
        Self {
            preset: p,
            fields: vec![recording, quality, audio],
        }
    }
    fn unsent_name(&self, store: &Store) -> Option<SharedString> {
        let name = store.get_preset_name();
        (name.trim() != self.preset.name.trim()).then_some(name)
    }

    fn show(&self, store: &Store, draft: Option<SharedString>) {
        let groups = ["Recording", "Video", "Audio"]
            .into_iter()
            .zip(&self.fields)
            .map(|(name, fields)| PresetGroup {
                name: name.into(),
                fields: ModelRc::new(VecModel::from(
                    fields.iter().map(|f| f.ui.clone()).collect::<Vec<_>>(),
                )),
            })
            .collect::<Vec<_>>();
        store.set_preset_groups(ModelRc::new(VecModel::from(groups)));
        store.set_preset_name(draft.unwrap_or_else(|| self.preset.name.as_str().into()));
        store.set_preset_path(self.preset.executable.to_string_lossy().as_ref().into());
    }
    fn read(&self, store: &Store) -> GamePreset {
        let mut preset = self.preset.clone();
        preset.name = store.get_preset_name().trim().to_owned();
        for (group, fields) in store.get_preset_groups().iter().zip(&self.fields) {
            for (row, field) in group.fields.iter().zip(fields) {
                (field.apply)(&mut preset, row.index as usize);
            }
        }
        preset
    }

    fn remember_submission(&mut self, store: &Store, preset: GamePreset) {
        self.preset = preset;
        // Keep the original option mappings, even if devices changed during editing.
        for (group, fields) in store.get_preset_groups().iter().zip(&mut self.fields) {
            for (row, field) in group.fields.iter().zip(fields) {
                field.ui.index = row.index;
            }
        }
    }
}

impl App {
    pub(super) fn preset_status(&mut self, ui: &Dashboard, presets: Option<Vec<GamePreset>>) {
        let store = ui.global::<Store>();
        store.set_has_presets(presets.is_some());
        let next = presets.unwrap_or_default();
        // A removed game or a name already confirmed by the recorder needs no draft.
        self.preset_name_drafts.retain(|key, name| {
            next.iter()
                .any(|p| executable_key(&p.executable) == *key && p.name.trim() != name.trim())
        });
        if self.presets == next {
            return;
        }
        let mut rows: Vec<_> = next
            .iter()
            .map(|p| PresetItem {
                name: p.name.as_str().into(),
                path: p.executable.to_string_lossy().as_ref().into(),
                mode: match p.mode {
                    GameMode::Clips => "Clips",
                    GameMode::Session => "Full session",
                    GameMode::Off => "Off",
                }
                .into(),
            })
            .collect();
        rows.sort_by_cached_key(|r| r.name.to_lowercase());
        store.set_preset_items(ModelRc::new(VecModel::from(rows)));
        self.presets = next;
    }
    fn edit_preset(&mut self, ui: &Dashboard, path: PathBuf, name: String) {
        let key = executable_key(&path);
        let existing = self
            .presets
            .iter()
            .find(|p| executable_key(&p.executable) == key);
        let store = ui.global::<Store>();
        store.set_existing_preset(existing.is_some());
        let initial = self
            .pending_presets
            .get(&key)
            .and_then(|pending| pending.latest_save.as_ref())
            .or(existing);
        let create = initial.is_none();
        let editor = Editor::new(
            initial.cloned().unwrap_or(GamePreset {
                executable: path,
                name,
                ..Default::default()
            }),
            &self.sources,
            store.get_has_replay_options(),
        );
        let draft = self.preset_name_drafts.remove(&key).filter(|_| !create);
        editor.show(&store, draft);
        self.preset_editor = Some(editor);
        if create {
            self.submit_preset(ui, false, true);
        }
    }

    pub(super) fn submit_preset(&mut self, ui: &Dashboard, remove: bool, create: bool) {
        // A focus loss or close after disconnect must not save a stale full preset.
        if self.settings.is_some() && !ui.get_connected() {
            return;
        }
        let store = ui.global::<Store>();
        let Some(editor) = &self.preset_editor else {
            return;
        };
        let preset = editor.read(&store);
        let cmd = if remove {
            Command::RemoveGamePreset {
                executable: preset.executable.clone(),
            }
        } else {
            if !create && preset == editor.preset {
                return;
            }
            if let Err(e) = preset.validate() {
                message(ui, e.to_string());
                store.set_preset_name(editor.preset.name.as_str().into());
                return;
            }
            Command::SaveGamePreset {
                preset: Box::new(preset.clone()),
            }
        };
        if self.send(ui, Job::Preset(cmd)) {
            let pending = self
                .pending_presets
                .entry(executable_key(&preset.executable))
                .or_default();
            pending.count += 1;
            pending.latest_save = (!remove).then(|| preset.clone());
            self.preset_editor
                .as_mut()
                .unwrap()
                .remember_submission(&store, preset);
            store.set_preset_pending(true);
        } else {
            editor.show(&store, None);
        }
    }

    pub(super) fn preset_result(
        &mut self,
        ui: &Dashboard,
        path: PathBuf,
        removed: bool,
        result: Result<(), String>,
    ) {
        if let Err(error) = &result {
            message(ui, error.as_str());
        }
        let key = executable_key(&path);
        let Some(pending) = self.pending_presets.get_mut(&key) else {
            return;
        };
        if removed && result.is_ok() {
            self.preset_name_drafts.remove(&key);
        }
        // Replies arrive in order. Only the last one for this game settles its draft.
        pending.count -= 1;
        if pending.count != 0 {
            return;
        }
        self.pending_presets.remove(&key);
        let store = ui.global::<Store>();
        store.set_preset_pending(!self.pending_presets.is_empty());
        if self
            .preset_editor
            .as_ref()
            .is_none_or(|e| executable_key(&e.preset.executable) != key)
        {
            return;
        }
        if removed && result.is_ok() {
            self.clear_preset_editor(&store);
        } else if ui.get_connected() {
            self.reconcile_preset_editor(&store);
        }
    }

    pub(super) fn reconcile_preset_editor(&mut self, store: &Store) {
        let Some(current) = &self.preset_editor else {
            return;
        };
        let key = executable_key(&current.preset.executable);
        if self.pending_presets.contains_key(&key) {
            return;
        }
        let Some(saved) = self
            .presets
            .iter()
            .find(|p| executable_key(&p.executable) == key)
        else {
            self.clear_preset_editor(store);
            return;
        };
        store.set_existing_preset(true);
        if saved != &current.preset {
            let editor = Editor::new(saved.clone(), &self.sources, store.get_has_replay_options());
            editor.show(store, current.unsent_name(store));
            self.preset_editor = Some(editor);
        }
    }

    fn clear_preset_editor(&mut self, store: &Store) {
        self.preset_editor = None;
        store.set_existing_preset(false);
        store.set_preset_path("".into());
    }
}

pub(super) fn attach(ui: &Dashboard, app: &Rc<RefCell<App>>) {
    let store = ui.global::<Store>();
    let weak = ui.as_weak();
    let state = app.clone();
    store.on_edit_preset(move |path, name| {
        let Some(ui) = weak.upgrade() else { return };
        let path = if path.is_empty() {
            match dialogs::game_executable(&ui) {
                Ok(Some(p)) => p,
                Ok(None) => return,
                Err(e) => {
                    message(&ui, e.to_string());
                    return;
                }
            }
        } else {
            PathBuf::from(path.as_str())
        };
        let name = if name.is_empty() {
            path.file_stem()
                .and_then(|v| v.to_str())
                .unwrap_or("Game")
                .to_owned()
        } else {
            name.to_string()
        };
        state.borrow_mut().edit_preset(&ui, path, name);
    });
    let weak = ui.as_weak();
    let state = app.clone();
    store.on_close_preset(move || {
        if let Some(ui) = weak.upgrade() {
            let mut app = state.borrow_mut();
            app.submit_preset(&ui, false, false);
            let store = ui.global::<Store>();
            // Offline, keep only the unsent text. Reopen with fresh recorder settings.
            if !ui.get_connected()
                && let Some(editor) = &app.preset_editor
                && let Some(name) = editor.unsent_name(&store)
            {
                let key = executable_key(&editor.preset.executable);
                app.preset_name_drafts.insert(key, name);
            }
            app.clear_preset_editor(&store);
        }
    });
    let weak = ui.as_weak();
    let state = app.clone();
    store.on_submit_preset(move |remove| {
        let Some(ui) = weak.upgrade() else { return };
        if let Ok(mut app) = state.try_borrow_mut() {
            app.submit_preset(&ui, remove, false);
        }
    });
}
