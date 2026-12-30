use crate::{Dashboard, Store};
use slint::{
    ComponentHandle,
    winit_030::winit::{
        event::WindowEvent,
        keyboard::{Key, ModifiersState, NamedKey},
        platform::modifier_supplement::KeyEventExtModifierSupplement,
    },
};

pub(super) fn attach(ui: &Dashboard) {
    let weak = ui.as_weak();
    ui.global::<Store>().on_record_shortcut(move |row| {
        if let Some(ui) = weak.upgrade() {
            let active = (0..9).contains(&row) && ui.get_connected() && !ui.get_shortcuts_pending();
            ui.set_capture_row(if active { row } else { -1 });
        }
    });
}

const MAC: bool = cfg!(target_os = "macos");
const LAST_FUNCTION: u8 = if MAC { 20 } else { 24 };

fn chord(key: &Key, unmodified: &Key, modifiers: ModifiersState) -> Option<String> {
    let trigger = match key {
        Key::Character(s) if s.len() == 1 && s.as_bytes()[0].is_ascii_alphanumeric() => {
            s.to_ascii_uppercase()
        }
        // Prefer the logical digit on layouts that require Shift to type it.
        Key::Character(_)
            if modifiers.shift_key()
                && let Key::Character(s) = unmodified
                && matches!(s.as_bytes(), [b'0'..=b'9']) =>
        {
            s.to_string()
        }
        Key::Named(key) => {
            let name = format!("{key:?}");
            let n = name.strip_prefix('F')?.parse::<u8>().ok()?;
            if !(1..=LAST_FUNCTION).contains(&n) || n == 12 {
                return None;
            }
            name
        }
        _ => return None,
    };
    let mut keys = Vec::new();
    if modifiers.control_key() {
        keys.push("Ctrl")
    }
    if modifiers.alt_key() {
        keys.push(if MAC { "Option" } else { "Alt" })
    }
    if modifiers.shift_key() {
        keys.push("Shift")
    }
    if modifiers.super_key() {
        keys.push(if MAC { "Cmd" } else { "Super" })
    }
    keys.push(&trigger);
    Some(keys.join("+"))
}

pub(super) fn handle(ui: &Dashboard, event: &WindowEvent, modifiers: &mut ModifiersState) -> bool {
    match event {
        WindowEvent::ModifiersChanged(state) => *modifiers = state.state(),
        WindowEvent::Focused(false) => {
            *modifiers = ModifiersState::empty();
            ui.set_capture_row(-1);
        }
        WindowEvent::KeyboardInput { event, .. } if ui.get_capture_row() >= 0 => {
            if !event.state.is_pressed() || event.repeat {
                return true;
            }
            match &event.logical_key {
                Key::Named(NamedKey::Escape | NamedKey::Tab) => {
                    ui.set_capture_row(-1);
                    return event.logical_key != Key::Named(NamedKey::Tab);
                }
                Key::Named(
                    NamedKey::Control | NamedKey::Shift | NamedKey::Super | NamedKey::Alt,
                ) => return true,
                _ => {}
            }
            #[cfg(target_os = "macos")]
            let key = &event.key_without_modifiers();
            #[cfg(target_os = "linux")]
            let key = &event.logical_key;
            let Some(chord) = chord(key, &event.key_without_modifiers(), *modifiers) else {
                crate::app::message(
                    ui,
                    format!(
                        "Use a letter, digit or F1–F{LAST_FUNCTION} except F12. Escape cancels."
                    ),
                );
                return true;
            };
            let mut draft = ui.get_shortcut_draft();
            if !draft.set_key(ui.get_capture_row(), chord) {
                return false;
            }
            ui.set_capture_row(-1);
            ui.set_shortcut_draft(draft);
            ui.global::<Store>().invoke_save_shortcuts();
            return true;
        }
        _ => {}
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shifted_digits_keep_the_modifier_on_both_keyboard_layouts() {
        let shift = ModifiersState::SHIFT;
        let key = |s: &str| Key::Character(s.into());
        assert_eq!(
            chord(&key("!"), &key("1"), ModifiersState::CONTROL | shift).as_deref(),
            Some("Ctrl+Shift+1")
        );
        assert_eq!(
            chord(&key("1"), &key("&"), shift).as_deref(),
            Some("Shift+1")
        );
        assert!(chord(&key("!"), &key("1"), ModifiersState::empty()).is_none());
        assert!(chord(&key("?"), &key("/"), shift).is_none());
    }
}
