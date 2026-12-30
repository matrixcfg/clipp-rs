use super::{ACTIONS, Chord, Keys, Trigger};
use crate::runtime::Event;
use anyhow::{Result, ensure};
use std::{os::fd::AsFd, sync::mpsc::SyncSender};
use tokio::sync::watch;
use x11rb::{
    connection::Connection,
    errors::ReplyError,
    protocol::{ErrorKind, Event as XEvent, xproto::*},
    rust_connection::RustConnection,
};
use xkeysym::key;

struct Keyboard {
    symbols: [[Keysym; 2]; 256],
    locks: u16,
    alt: u16,
    logo: u16,
}

impl Keyboard {
    fn read(x: &RustConnection) -> Result<Self> {
        let first = x.setup().min_keycode;
        let map = x.get_keyboard_mapping(first, x.setup().max_keycode - first + 1)?;
        let modifiers = x.get_modifier_mapping()?;
        let map = map.reply()?;
        ensure!(map.keysyms_per_keycode != 0, "Empty X11 keyboard map");
        let mut symbols = [[0; 2]; 256];
        let groups = map.keysyms.chunks(usize::from(map.keysyms_per_keycode));
        for (symbol, group) in symbols[usize::from(first)..].iter_mut().zip(groups) {
            *symbol = [group[0], group.get(1).copied().unwrap_or(0)];
        }
        Ok(Self::new(symbols, &modifiers.reply()?))
    }

    fn new(symbols: [[Keysym; 2]; 256], modifiers: &GetModifierMappingReply) -> Self {
        let mut map = Self {
            symbols,
            locks: 0,
            alt: 0,
            logo: 0,
        };
        let width = usize::from(modifiers.keycodes_per_modifier()).max(1);
        for (slot, codes) in modifiers.keycodes.chunks(width).enumerate() {
            for code in codes {
                let mask = 1 << slot;
                match map.symbols[usize::from(*code)][0] {
                    key::Caps_Lock | key::Shift_Lock | key::Num_Lock | key::Scroll_Lock => {
                        map.locks |= mask
                    }
                    key::Alt_L | key::Alt_R => map.alt |= mask,
                    key::Super_L | key::Super_R => map.logo |= mask,
                    _ => {}
                }
            }
        }
        // Never ignore an active shortcut modifier on an overlapping keymap.
        map.locks &= !(map.alt | map.logo | u16::from(ModMask::CONTROL | ModMask::SHIFT));
        map
    }

    fn resolve(&self, chord: Chord) -> Option<(Keycode, u16)> {
        let sym = match chord.trigger {
            Trigger::Function(n) => key::F1 + u32::from(n) - 1,
            Trigger::Key(c) => u32::from(c.to_ascii_lowercase()),
        };
        // Keep base-key bindings, including Shift+1 on a key that types '!'.
        // Some layouts only offer digits at the shifted level.
        let find = |level: usize| self.symbols.iter().position(|s| s[level] == sym);
        let code = match find(0) {
            Some(code) => code,
            None if chord.shift && (key::_0..=key::_9).contains(&sym) => find(1)?,
            None => return None,
        };
        let mut mods = 0;
        for (enabled, mask) in [
            (chord.control, u16::from(ModMask::CONTROL)),
            (chord.shift, u16::from(ModMask::SHIFT)),
            (chord.alt, self.alt),
            (chord.super_key, self.logo),
        ] {
            if enabled {
                if !mask.is_power_of_two() || mods & mask != 0 {
                    return None;
                }
                mods |= mask;
            }
        }
        Some((code as Keycode, mods))
    }

    fn lock_variants(&self) -> impl Iterator<Item = u16> {
        (0..=self.locks).filter(|mask| mask & !self.locks == 0)
    }
}

type Binding = (Keycode, u16, fn() -> Event);

fn register(
    keyboard: &Keyboard,
    keys: Keys,
    events: &SyncSender<Event>,
    mut grab: impl FnMut(Keycode, u16) -> Result<(), ReplyError>,
) -> Result<Vec<Binding>> {
    let resolved = keys.map(|key| key.and_then(|key| keyboard.resolve(key)));
    let mut bound = Vec::new();
    for (i, (_, description, action)) in ACTIONS.into_iter().enumerate() {
        if keys[i].is_none() {
            continue;
        }
        let Some((code, mods)) = resolved[i] else {
            let _ = events.try_send(Event::Notice(format!(
                "Shortcut error: {description} is unavailable on this keyboard"
            )));
            continue;
        };
        // Different modifier names can share an X11 mask. Skip both actions
        // before grabbing any lock variant, and report each conflict once.
        if let Some(j) = (0..resolved.len()).find(|&j| i != j && resolved[i] == resolved[j]) {
            if j < i {
                let other = ACTIONS[j].1;
                let _ = events.try_send(Event::Notice(format!(
                    "Shortcut error: {other} and {description} use the same keys on this keyboard"
                )));
            }
            continue;
        }
        let mut conflict = false;
        for extra in keyboard.lock_variants() {
            let mask = mods | extra;
            match grab(code, mask) {
                Ok(()) => bound.push((code, mask, action)),
                Err(ReplyError::X11Error(e)) if e.error_kind == ErrorKind::Access => {
                    conflict = true;
                }
                Err(e) => return Err(e.into()),
            }
        }
        if conflict {
            let _ = events.try_send(Event::Notice(format!(
                "Shortcut error: {description} is already in use"
            )));
        }
    }
    Ok(bound)
}

pub(super) async fn listen(
    keys: Keys,
    events: &SyncSender<Event>,
    rx: &mut watch::Receiver<Keys>,
) -> Result<()> {
    let (x, screen) = x11rb::connect(None)?;
    let root = x.setup().roots[screen].root;
    let bind = || {
        register(&Keyboard::read(&x)?, keys, events, |code, mask| {
            x.grab_key(
                false,
                root,
                mask.into(),
                code,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )?
            .check()
        })
    };
    let mut bound = bind()?;
    // SAFETY: this task exclusively owns the connection, and the borrowed
    // socket stays open until the registration has been dropped.
    let fd = unsafe { tokio::io::unix::AsyncFd::register(x.stream().as_fd()) }
        .map_err(std::io::Error::from)?;
    let mut released = None;
    loop {
        while let Some(event) = x.poll_for_event()? {
            match event {
                XEvent::MappingNotify(e) if e.request != Mapping::POINTER => {
                    // This connection owns only the recorder's passive grabs.
                    x.ungrab_key(0, root, ModMask::ANY)?.check()?;
                    bound = bind()?;
                    released = None;
                }
                XEvent::KeyRelease(e) => released = Some((e.detail, e.time)),
                XEvent::KeyPress(e) if released != Some((e.detail, e.time)) => {
                    let mods = u16::from(e.state) & 0xff;
                    if let Some((_, _, action)) =
                        bound.iter().find(|(k, m, _)| *k == e.detail && *m == mods)
                    {
                        let _ = events.try_send(action());
                    }
                }
                _ => {}
            }
        }
        tokio::select! {
            ready = fd.readable() => ready?.clear_ready(),
            _ = rx.wait_for(|next| *next != keys) => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tray::{chord, validate};
    use std::sync::mpsc::sync_channel;
    use x11rb::{extension_manager::ExtensionManager, x11_utils::X11Error};

    fn keyboard(codes: &[u8]) -> Keyboard {
        let mut symbols = [0; 256];
        symbols[21] = key::F8;
        symbols[32] = key::Alt_L;
        symbols[33] = key::Alt_R;
        symbols[34] = key::Super_L;
        symbols[35] = key::Caps_Lock;
        symbols[36] = key::Num_Lock;
        symbols[37] = key::Scroll_Lock;
        Keyboard::new(
            symbols.map(|sym| [sym, 0]),
            &GetModifierMappingReply {
                keycodes: codes.into(),
                ..Default::default()
            },
        )
    }

    #[test]
    fn shifted_digits_prefer_base_keys_and_require_shift_for_the_second_level() {
        let mut map = keyboard(&[]);
        let shifted = chord("Shift+1").unwrap().unwrap();
        let shift = u16::from(ModMask::SHIFT);
        map.symbols[10] = [key::ampersand, key::_1];
        assert_eq!(map.resolve(shifted), Some((10, shift)));
        assert!(map.resolve(chord("1").unwrap().unwrap()).is_none());
        map.symbols[11] = [key::_1, key::exclam];
        assert_eq!(map.resolve(shifted), Some((11, shift)));
    }

    #[test]
    fn remapped_locks_do_not_swallow_active_modifiers() {
        // Alt occupies Mod2, where many keyboards put Num Lock.
        let map = keyboard(&[0, 35, 0, 34, 32, 36, 0, 37]);
        let binding = chord("Alt+Super+F8").unwrap().unwrap();
        assert_eq!(
            map.resolve(binding),
            Some((21, u16::from(ModMask::M1 | ModMask::M2)))
        );
        let variants = map.lock_variants().collect::<Vec<_>>();
        assert_eq!(variants.len(), 8);
        assert!(variants.contains(&u16::from(ModMask::LOCK | ModMask::M3 | ModMask::M5)));
        assert!(variants.iter().all(|m| m & u16::from(ModMask::M2) == 0));
    }

    #[test]
    fn unavailable_or_ambiguous_modifiers_never_become_plain_function_keys() {
        let alt = chord("Alt+F8").unwrap().unwrap();
        for map in [keyboard(&[]), keyboard(&[0, 0, 0, 32, 33, 0, 0, 0])] {
            assert!(map.resolve(alt).is_none());
            assert_eq!(map.resolve(chord("F8").unwrap().unwrap()), Some((21, 0)));
        }
    }

    #[test]
    fn replay_modifiers_dispatch_distinct_actions() -> Result<()> {
        let mut keys = validate("F8", "", "", "").unwrap();
        keys[5] = chord("Shift+F8")?;
        keys[6] = chord("Ctrl+F8")?;
        keys[7] = chord("Alt+F8")?;
        let (events, rx) = sync_channel(4);
        let map = keyboard(&[0, 0, 0, 32, 0, 0, 0, 0]);
        let bound = register(&map, keys, &events, |_, _| Ok(()))?;
        assert!(rx.try_recv().is_err());
        assert_eq!(bound.len(), 4);
        assert!(matches!((bound[0].2)(), Event::Save));
        for (i, mask) in [ModMask::SHIFT, ModMask::CONTROL, ModMask::M1]
            .into_iter()
            .enumerate()
        {
            let (code, mods, action) = bound[i + 1];
            assert_eq!((code, mods), (21, u16::from(mask)));
            assert!(matches!(action(), Event::AlternateReplay(slot) if slot == i));
        }
        Ok(())
    }

    #[test]
    fn remapped_shortcuts_skip_both_colliding_actions_before_grabbing() {
        let keys = validate("Alt+F8", "Super+F8", "F8", "").unwrap();
        let (events, rx) = sync_channel(8);
        let distinct = keyboard(&[0, 35, 0, 32, 34, 0, 0, 0]);
        let bound = register(&distinct, keys, &events, |_, _| Ok(())).unwrap();
        assert_eq!(bound.len(), 6);
        assert!(rx.try_recv().is_err());

        // Alt and Super now both occupy Mod1, with two keycodes per slot.
        let shared = keyboard(&[0, 0, 35, 0, 0, 0, 32, 34, 0, 0, 0, 0, 0, 0, 0, 0]);
        let bound = register(&shared, keys, &events, |code, mask| {
            assert_eq!(code, 21);
            assert_eq!(mask & u16::from(ModMask::M1), 0);
            Ok(())
        })
        .unwrap();
        assert_eq!(bound.len(), 2);
        assert!(
            bound
                .iter()
                .all(|(_, _, action)| matches!(action(), Event::Bookmark))
        );
        assert!(matches!(rx.try_recv(), Ok(Event::Notice(s))
            if s.contains("Save replay") && s.contains("Start or stop recording")));
        assert!(rx.try_recv().is_err());
    }

    fn grab_error(code: u8) -> ReplyError {
        let mut packet = [0; 32];
        packet[1] = code;
        packet[10] = GRAB_KEY_REQUEST;
        X11Error::try_parse(&packet, &ExtensionManager::default())
            .unwrap()
            .into()
    }

    #[test]
    fn grab_conflict_keeps_available_lock_variants() {
        let map = keyboard(&[0, 35, 0, 0, 0, 0, 0, 0]);
        let keys = validate("F8", "", "", "").unwrap();
        let (events, rx) = sync_channel(2);
        let bound = register(&map, keys, &events, |_, mask| {
            if mask == 0 {
                Err(grab_error(ACCESS_ERROR))
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(bound.len(), 1);
        assert_eq!(bound[0].1, u16::from(ModMask::LOCK));
        assert!(matches!(rx.try_recv(), Ok(Event::Notice(s)) if s.contains("already in use")));
    }

    #[test]
    fn failed_grab_checks_propagate_instead_of_reporting_conflicts() {
        let map = keyboard(&[0, 35, 0, 0, 0, 0, 0, 0]);
        let keys = validate("F8", "", "", "").unwrap();
        let (events, rx) = sync_channel(2);
        let error = register(&map, keys, &events, |_, mask| {
            if mask == 0 {
                Ok(())
            } else {
                Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe).into())
            }
        })
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ReplyError>(),
            Some(ReplyError::ConnectionError(_))
        ));
        assert!(register(&map, keys, &events, |_, _| Err(grab_error(VALUE_ERROR))).is_err());
        assert!(rx.try_recv().is_err());
    }
}
