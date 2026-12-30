#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

#[cfg(unix)]
pub(crate) use platform::autostart;
pub(crate) use platform::{Tray, recording_sound, spawn};
#[cfg(target_os = "macos")]
pub(crate) use platform::{check_application, run, talk_events};

use anyhow::{Context, Result, bail, ensure};
use clipp_protocol::Settings;

struct ShortcutRules {
    partial_registration: bool,
    last_function: u8,
    help: &'static str,
    aliases: &'static [(&'static str, &'static str)],
}

#[cfg(target_os = "macos")]
use macos::SHORTCUTS;
#[cfg(not(target_os = "macos"))]
const SHORTCUTS: ShortcutRules = ShortcutRules {
    partial_registration: cfg!(windows),
    last_function: 24,
    help: "Use Ctrl, Alt, Shift or Win with a letter, digit or F-key (F12 is reserved)",
    aliases: &[],
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Trigger {
    Key(u8),
    Function(u8),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Chord {
    control: bool,
    alt: bool,
    shift: bool,
    super_key: bool,
    trigger: Trigger,
}

// Replay, session, bookmark, shared replay/bookmark, screenshot, three alternate replays, clip and copy, preview.
const SLOT_COUNT: usize = 10;
type Keys = [Option<Chord>; SLOT_COUNT];

fn chord(s: &str) -> Result<Option<Chord>> {
    if s.trim().is_empty() {
        return Ok(None);
    }
    let (mut control, mut alt, mut shift, mut super_key) = (false, false, false, false);
    let mut key = None;
    for part in s.split('+') {
        let part = part.trim().to_ascii_uppercase();
        let part = SHORTCUTS
            .aliases
            .iter()
            .find_map(|&(name, alias)| (name == part).then_some(alias))
            .unwrap_or(&part);
        let modifier = match part {
            "CTRL" | "CONTROL" => Some(&mut control),
            "ALT" => Some(&mut alt),
            "SHIFT" => Some(&mut shift),
            "WIN" | "SUPER" => Some(&mut super_key),
            _ => None,
        };
        if let Some(flag) = modifier {
            ensure!(!*flag, "Duplicate modifier");
            *flag = true;
            continue;
        }
        let trigger = if part.len() == 1 && part.as_bytes()[0].is_ascii_alphanumeric() {
            Trigger::Key(part.as_bytes()[0])
        } else if let Some(n) = part
            .strip_prefix('F')
            .and_then(|n| n.parse::<u8>().ok())
            .filter(|n| (1..=SHORTCUTS.last_function).contains(n) && *n != 12)
        {
            Trigger::Function(n)
        } else {
            bail!(SHORTCUTS.help)
        };
        ensure!(
            key.replace(trigger).is_none(),
            "Use one non-modifier per shortcut"
        );
    }
    Ok(Some(Chord {
        control,
        alt,
        shift,
        super_key,
        trigger: key.context("Shortcut needs a key")?,
    }))
}
fn validate(save: &str, session: &str, bookmark: &str, screenshot: &str) -> Result<Keys> {
    let (save, session, bookmark, screenshot) = (
        chord(save)?,
        chord(session)?,
        chord(bookmark)?,
        chord(screenshot)?,
    );
    ensure!(
        session.is_none() || (session != save && session != bookmark),
        "Choose a separate shortcut for starting and stopping a session"
    );
    ensure!(
        screenshot.is_none() || ![save, session, bookmark].contains(&screenshot),
        "Choose a separate screenshot shortcut"
    );
    if save.is_some() && save == bookmark {
        Ok([
            None, session, None, save, screenshot, None, None, None, None, None,
        ])
    } else {
        Ok([
            save, session, bookmark, None, screenshot, None, None, None, None, None,
        ])
    }
}

#[cfg(not(target_os = "macos"))]
impl Tray {
    pub fn bind_saved(&self, settings: &Settings) -> Result<()> {
        self.bind(settings)
    }
}

// Preserve recording shortcuts when preview or the screenshot default conflicts.
// Backends that install a subset report conflicts even after a successful bind.
pub(crate) fn bind_initial(
    settings: &mut Settings,
    bind: impl Fn(&Settings) -> Result<()>,
) -> Result<()> {
    let result = bind(settings);
    if result.is_ok() || (SHORTCUTS.partial_registration && bindings(settings).is_ok()) {
        return result;
    }
    // A conflicting optional shortcut must not disable unrelated recording keys.
    let assigned = |key: &Option<String>| key.as_ref().is_some_and(|s| !s.is_empty());
    for (skip_preview, skip_screenshot) in [(true, false), (false, true), (true, true)] {
        if (skip_preview && !assigned(&settings.preview_hotkey))
            || (skip_screenshot && !assigned(&settings.screenshot_hotkey))
        {
            continue;
        }
        let mut next = settings.clone();
        if skip_preview {
            next.preview_hotkey = None;
        }
        if skip_screenshot {
            next.screenshot_hotkey = Some(String::new());
        }
        if bindings(&next).is_err() {
            continue;
        }
        let retry = bind(&next);
        if retry.is_ok() || SHORTCUTS.partial_registration {
            *settings = next;
            retry?;
            break;
        }
    }
    result
}

pub(crate) fn bindings(settings: &Settings) -> Result<Keys> {
    let mut keys = validate(
        &settings.save_hotkey,
        &settings.session_hotkey,
        &settings.bookmark_hotkey,
        settings.screenshot_hotkey.as_deref().unwrap_or_default(),
    )?;
    for (index, (key, _)) in settings.alternate_replays().into_iter().enumerate() {
        let binding = chord(key)?;
        ensure!(
            binding.is_none() || !keys.contains(&binding),
            "Choose a separate shortcut for replay {}",
            index + 2
        );
        keys[5 + index] = binding;
    }
    if let Some(options) = &settings.replay_options {
        let binding = chord(&options.copy_key)?;
        ensure!(
            binding.is_none() || !keys.contains(&binding),
            "Choose a separate shortcut for Clip and copy"
        );
        keys[8] = binding;
    }
    let preview = chord(settings.preview_hotkey.as_deref().unwrap_or_default())?;
    ensure!(
        preview.is_none() || !keys.contains(&preview),
        "Choose a separate Quick Clip Preview shortcut"
    );
    keys[9] = preview;

    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bindings() {
        assert_eq!(
            chord("Ctrl+Alt+F8").unwrap(),
            Some(Chord {
                control: true,
                alt: true,
                trigger: Trigger::Function(8),
                shift: false,
                super_key: false
            })
        );
        assert!(validate("F8", "f8", "", "").is_err());
        assert!(validate("", "alt+f7", "F7 + ALT", "").is_err());
        assert!(validate("F8", "f8", "F8", "").is_err());
        assert!(validate("f7", "", "", "F7").is_err());
        assert!(validate("F8", "Alt+F7", "F8", "f8").is_err());
        assert!(chord("Ctrl+Shift").is_err());
        assert_eq!(validate("", "", "", "").unwrap(), Keys::default());
    }

    #[test]
    fn platform_shortcuts_preserve_aliases_and_reserved_keys() {
        assert!(chord("Ctrl+F12").is_err());
        assert!(chord("F25").is_err());
        assert_eq!(chord("F24").is_ok(), !cfg!(target_os = "macos"));
        assert_eq!(chord("Command+Option+A").is_ok(), cfg!(target_os = "macos"));
        assert!(chord("Command+Super+A").is_err());
    }

    #[test]
    fn preview_is_opt_in_and_cannot_replace_a_recording_shortcut() {
        let mut settings = clipp_protocol::Settings {
            screenshot_hotkey: Some("F7".into()),
            preferences: Some(clipp_protocol::Preferences {
                alternate_key: "F9".into(),
                alternate_seconds: 45,
                ..Default::default()
            }),
            ..Default::default()
        };
        let options = settings.replay_options.get_or_insert_default();
        options.copy_key = "Ctrl+F8".into();
        options.extra[0].key = "Shift+F8".into();
        options.extra[1].key = "F10".into();
        let mut expected = super::bindings(&settings).unwrap();
        assert_eq!(expected[9], None);
        for key in [
            "f8", "F7", "F7 + ALT", "f9", "Ctrl+F8", "Shift+F8", "F10", "Ctrl+F12",
        ] {
            settings.preview_hotkey = Some(key.into());
            assert!(super::bindings(&settings).is_err(), "{key}");
        }
        settings.preview_hotkey = Some("Ctrl+Alt+P".into());
        expected[9] = chord("Ctrl+Alt+P").unwrap();
        assert_eq!(super::bindings(&settings).unwrap(), expected);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn startup_preserves_recording_keys_through_optional_conflicts() {
        for (preview_taken, screenshot_taken) in [(true, false), (false, true), (true, true)] {
            let mut settings = Settings {
                preview_hotkey: Some("Ctrl+Alt+P".into()),
                screenshot_hotkey: Some("F7".into()),
                ..Default::default()
            };
            let result = bind_initial(&mut settings, |candidate| {
                let keys = super::bindings(candidate)?;
                assert_eq!(keys[3], chord("F8")?);
                ensure!(!screenshot_taken || keys[4].is_none(), "Screenshot in use");
                ensure!(!preview_taken || keys[9].is_none(), "Preview in use");
                Ok(())
            });
            assert!(result.is_err());
            let keys = super::bindings(&settings).unwrap();
            assert_eq!(keys[4].is_none(), screenshot_taken);
            assert_eq!(keys[9].is_none(), preview_taken);
        }
    }

    #[test]
    fn replay_chords_must_be_distinct_even_with_shared_bookmarks() -> Result<()> {
        let mut settings = clipp_protocol::Settings {
            screenshot_hotkey: Some("F7".into()),
            ..Default::default()
        };
        let second = settings.preferences.get_or_insert_default();
        second.alternate_key = "Shift+F8".into();
        second.alternate_seconds = 120;
        let options = settings.replay_options.get_or_insert_default();
        options.extra[0].key = "Ctrl+F8".into();
        options.extra[1].key = "Alt+F8".into();
        options.copy_key = "Ctrl+Shift+F8".into();
        let keys = super::bindings(&settings)?;
        assert_eq!(keys[3], chord("F8")?);
        assert_eq!(
            &keys[5..9],
            &[
                chord("Shift+F8")?,
                chord("Ctrl+F8")?,
                chord("Alt+F8")?,
                chord("Ctrl+Shift+F8")?
            ]
        );
        for conflict in [
            "f8",
            "f7 + ALT",
            "F7",
            "F8 + shift",
            "Control+F8",
            "Ctrl+Shift+F8",
            "F12",
        ] {
            settings.replay_options.as_mut().unwrap().extra[1].key = conflict.into();
            assert!(super::bindings(&settings).is_err(), "{conflict}");
        }
        settings.replay_options.as_mut().unwrap().extra[1]
            .key
            .clear();
        assert_eq!(super::bindings(&settings)?[7], None);
        Ok(())
    }

    #[test]
    fn shared_shortcut_uses_one_registration() {
        let f8 = chord("F8").unwrap();
        let session = chord("Alt+F7").unwrap();
        assert_eq!(
            validate("F8", "Alt+F7", " f8 ", "F7").unwrap(),
            [
                None,
                session,
                None,
                f8,
                chord("F7").unwrap(),
                None,
                None,
                None,
                None,
                None
            ]
        );
        assert_eq!(
            validate("F8", "", "Alt+F7", "").unwrap(),
            [f8, None, session, None, None, None, None, None, None, None]
        );
        assert_eq!(
            validate("", "Alt+F7", "F8", "").unwrap(),
            [None, session, f8, None, None, None, None, None, None, None]
        );
        assert_eq!(
            validate("F8", "Alt+F7", "", "").unwrap(),
            [f8, session, None, None, None, None, None, None, None, None]
        );
    }
}
