use super::{Event, Hotkeys, Keys};
use anyhow::{Context, Result, ensure};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, OnceLock, mpsc},
    time::Instant,
};

pub(super) enum Command {
    Bind(Edit),
    Restore(BindingChange),
    Notice(String),
    Stop,
}

pub(super) struct Commands(Mutex<Option<VecDeque<Command>>>);

impl Commands {
    pub(super) fn new() -> Self {
        Self(Mutex::new(Some(VecDeque::new())))
    }

    // Signal under the lock so the owner can neither miss the new entry nor
    // take a failed one. The event may coalesce any number of wake-ups.
    fn push(&self, command: Command, wake: impl FnOnce() -> bool) -> Result<()> {
        let mut pending = self.0.lock().unwrap();
        let queue = pending.as_mut().context("Tray is unavailable")?;
        queue.retain(|c| !matches!(c, Command::Bind(edit) if edit.expired()));
        let available = match command {
            Command::Bind(_) => !queue.iter().any(|c| matches!(c, Command::Bind(_))),
            Command::Notice(_) => {
                queue
                    .iter()
                    .filter(|c| matches!(c, Command::Notice(_)))
                    .count()
                    < 2
            }
            Command::Restore(_) | Command::Stop => unreachable!(),
        };
        ensure!(available && wake(), "Tray is unavailable");
        queue.push_back(command);
        Ok(())
    }

    pub(super) fn bind(
        &self,
        keys: Keys,
        deadline: Instant,
        wake: impl FnOnce() -> bool,
    ) -> Result<mpsc::Receiver<BindResult>> {
        // A zero-capacity send succeeds only if the controller accepted the
        // result. A buffered reply can race a timeout and commit a late edit.
        let (reply, result) = mpsc::sync_channel(0);
        let edit = Edit {
            keys,
            deadline,
            reply,
        };
        self.push(Command::Bind(edit), wake)?;
        Ok(result)
    }

    pub(super) fn restore(
        &self,
        rollback: Option<BindingChange>,
        wake: impl FnOnce() -> bool,
    ) -> Result<()> {
        let Some(rollback) = rollback else {
            return Ok(());
        };
        // Invalidate queued presses even if the owner exited or its wake fails.
        let _ = rollback.saved.set(false);
        let mut pending = self.0.lock().unwrap();
        let queue = pending.as_mut().context("Tray is unavailable")?;
        // The controller submits compensation before accepting another edit.
        // Keep it pending even if the wake fails. No caller needs to wait for it.
        queue.push_front(Command::Restore(rollback));
        ensure!(wake(), "Tray is unavailable");
        Ok(())
    }

    pub(super) fn notify(&self, text: &str, wake: impl FnOnce() -> bool) {
        let _ = self.push(Command::Notice(text.to_owned()), wake);
    }

    pub(super) fn stop(
        &self,
        mut wake: impl FnMut() -> bool,
        mut cancel_menu: impl FnMut(),
        mut still_running: impl FnMut() -> bool,
    ) {
        let mut pending = self.0.lock().unwrap();
        if let Some(queue) = pending.as_mut() {
            queue.push_back(Command::Stop);
        }
        let mut signalled = false;
        // A popup can enter its nested loop just after WM_CANCELMODE. Retry
        // until the owner takes Stop or exits, without touching a retired HWND.
        while pending.as_ref().is_some_and(|queue| !queue.is_empty()) {
            signalled = signalled || wake();
            cancel_menu();
            drop(pending);
            if !still_running() {
                break;
            }
            pending = self.0.lock().unwrap();
        }
    }

    pub(super) fn next(&self) -> Option<Command> {
        self.0.lock().unwrap().as_mut()?.pop_front()
    }

    pub(super) fn disconnect(&self) {
        self.0.lock().unwrap().take();
    }
}

type BindResult = Result<Option<BindingChange>, String>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BindingChange {
    revision: u64,
    previous: Hotkeys,
    saved: Arc<OnceLock<bool>>,
}

impl BindingChange {
    pub(crate) fn commit(self) {
        let _ = self.saved.set(true);
    }

    pub(super) fn hotkey(&self, active: &Hotkeys, slot: usize, event: Event) -> Option<Event> {
        if active.revision != self.revision || active.keys[slot] == self.previous.keys[slot] {
            return Some(event);
        }
        match self.saved.get() {
            Some(true) => Some(event),
            Some(false) => None,
            None => Some(Event::PendingHotkey(Box::new(event), self.saved.clone())),
        }
    }

    pub(super) fn apply(
        mut self,
        active: &mut Hotkeys,
        replace: impl FnOnce(Hotkeys, Hotkeys) -> Result<()>,
    ) -> Result<()> {
        if active.revision != self.revision {
            return Ok(());
        }
        // The Windows queue may have drained while settings were being saved.
        self.previous.changes_since_drain = active.changes_since_drain + 1;
        active.install(self.previous, replace)
    }
}

pub(super) struct Edit {
    keys: Keys,
    deadline: Instant,
    reply: mpsc::SyncSender<BindResult>,
}

impl Edit {
    fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    pub(super) fn apply(
        self,
        active: &mut Hotkeys,
        mut replace: impl FnMut(Hotkeys, Hotkeys) -> Result<()>,
    ) -> BindResult {
        if self.expired() {
            return Ok(None);
        }
        if self.keys == active.keys {
            let _ = self.reply.send(Ok(None));
            return Ok(None);
        }
        let Some((new, restored)) = active.edit(self.keys) else {
            let _ = self.reply.send(Err("Tray is unavailable".into()));
            return Ok(None);
        };
        let change = BindingChange {
            revision: new.revision,
            previous: restored,
            saved: Arc::default(),
        };
        let result = active.install(new, &mut replace);
        let error = match result {
            Ok(()) if !self.expired() && self.reply.send(Ok(Some(change.clone()))).is_ok() => {
                return Ok(Some(change));
            }
            Ok(()) => None,
            Err(error) => Some(error.to_string()),
        };
        if change.apply(active, replace).is_err() {
            let error = error.unwrap_or_else(|| "Shortcut edit timed out".into());
            let message = format!("{error}; previous shortcuts could not be restored");
            if let Err(mpsc::SendError(Err(message))) = self.reply.send(Err(message)) {
                return Err(message);
            }
        } else if let Some(error) = error {
            let _ = self.reply.send(Err(error));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tray::{
        bindings, validate,
        windows::{hotkey_event, recorder_event, replace_with},
    };
    use std::{cell::Cell, thread, time::Duration};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_F7, VK_F8, VK_F9};

    const TIMEOUT: Duration = Duration::from_secs(3);

    fn keys(save: &str) -> Keys {
        validate(save, "", "", "").unwrap()
    }

    fn dispatch(active: &Hotkeys, id: i32, key: u16) -> Option<Event> {
        hotkey_event(active, None, id as usize, (key as isize) << 16)
    }

    fn bind(
        commands: &Commands,
        active: &mut Hotkeys,
        requested: Keys,
        replace: impl FnMut(Hotkeys, Hotkeys) -> Result<()>,
    ) -> BindResult {
        let result = commands
            .bind(requested, Instant::now() + TIMEOUT, || true)
            .unwrap();
        finish_bind(commands, active, result, replace)
    }

    fn finish_bind(
        commands: &Commands,
        active: &mut Hotkeys,
        result: mpsc::Receiver<BindResult>,
        replace: impl FnMut(Hotkeys, Hotkeys) -> Result<()>,
    ) -> BindResult {
        let Some(Command::Bind(edit)) = commands.next() else {
            panic!("missing edit")
        };
        thread::scope(|scope| {
            let client = scope.spawn(move || result.recv_timeout(TIMEOUT).unwrap());
            edit.apply(active, replace).unwrap();
            client.join().unwrap()
        })
    }

    #[test]
    fn failed_wakes_leave_capacity_for_retries_and_keep_older_notices() {
        let commands = Commands::new();
        let mut active = Hotkeys::new(keys("F7"));
        assert!(
            commands
                .bind(keys("F8"), Instant::now() + TIMEOUT, || false)
                .is_err()
        );
        bind(&commands, &mut active, keys("F9"), |_, new| {
            assert_eq!(new.keys, keys("F9"));
            Ok(())
        })
        .unwrap();
        assert_eq!(active.keys, keys("F9"));
        let unchanged = bind(&commands, &mut active, keys("F9"), |_, _| {
            panic!("already bound")
        })
        .unwrap();
        commands
            .restore(unchanged, || panic!("nothing to undo"))
            .unwrap();

        commands.notify("first", || true);
        commands.notify("lost", || false);
        commands.notify("lost again", || false);
        commands.notify("second", || true);
        commands.notify("full", || panic!("over capacity"));
        for expected in ["first", "second"] {
            assert!(matches!(commands.next(), Some(Command::Notice(s)) if s == expected));
        }
        assert!(commands.next().is_none());
    }

    #[test]
    fn queued_timeout_cannot_register_or_block_a_retry() {
        let commands = Commands::new();
        let mut active = Hotkeys::new(keys("F7"));
        let expire = || {
            let result = commands.bind(keys("F8"), Instant::now(), || true).unwrap();
            assert_eq!(
                result.recv_timeout(Duration::ZERO),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
        };
        expire();
        let Some(Command::Bind(edit)) = commands.next() else {
            panic!("missing edit")
        };
        edit.apply(&mut active, |_, _| panic!("expired edit applied"))
            .unwrap();
        assert_eq!(active.keys, keys("F7"));
        expire();
        bind(&commands, &mut active, keys("F9"), |_, _| Ok(())).unwrap();
        assert_eq!(active.keys, keys("F9"));
    }

    #[test]
    fn alternate_hotkeys_dispatch_and_rollback_without_desktop_input() -> Result<()> {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_SHIFT};
        let commands = Commands::new();
        let mut settings = clipp_protocol::Settings::default();
        let mut active = Hotkeys::new(bindings(&settings)?);
        let second = settings.preferences.get_or_insert_default();
        second.alternate_key = "Shift+F8".into();
        second.alternate_seconds = 120;
        let options = settings.replay_options.get_or_insert_default();
        options.extra[0].key = "Ctrl+F8".into();
        options.extra[1].key = "Alt+F8".into();
        options.copy_key = "Ctrl+Shift+F8".into();
        let requested = bindings(&settings)?;
        for busy in [7, 8] {
            let mut startup = Hotkeys::new(Keys::default());
            let result = crate::tray::windows::bind_startup(requested, |keys| {
                if let Some(edit) = bind(&commands, &mut startup, keys, |old, new| {
                    replace_with(old, new, |_| {}, |_, key| Some(key) != requested[busy])
                })
                .map_err(anyhow::Error::msg)?
                {
                    edit.commit();
                }
                Ok(())
            });
            assert!(result.is_err());
            let mut expected = requested;
            expected[busy] = None;
            assert_eq!(startup.keys, expected);
        }
        let old = active.keys;
        let error = bind(&commands, &mut active, requested, |old, new| {
            replace_with(old, new, |_| {}, |_, key| Some(key) != requested[7])
        })
        .unwrap_err();
        assert!(error.contains("fourth replay"));
        assert_eq!(active.keys, old);
        bind(&commands, &mut active, requested, |_, _| Ok(()))
            .unwrap()
            .unwrap()
            .commit();
        for (index, modifier) in [MOD_SHIFT, MOD_CONTROL, MOD_ALT].into_iter().enumerate() {
            let id = active.id(5 + index) as usize;
            let chord = ((VK_F8 as isize) << 16) | modifier as isize;
            assert!(matches!(hotkey_event(&active, None, id, chord),
                Some(Event::AlternateReplay(slot)) if slot == index));
        }
        let chord = ((VK_F8 as isize) << 16) | (MOD_CONTROL | MOD_SHIFT) as isize;
        assert!(matches!(
            hotkey_event(&active, None, active.id(8) as usize, chord),
            Some(Event::SaveAndCopy)
        ));
        let retired = active.id(7);
        let mut cleared = requested;
        cleared[7] = None;
        bind(&commands, &mut active, cleared, |_, _| Ok(()))
            .unwrap()
            .unwrap()
            .commit();
        assert!(
            hotkey_event(
                &active,
                None,
                retired as usize,
                ((VK_F8 as isize) << 16) | MOD_ALT as isize
            )
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn queued_session_stop_survives_an_unrelated_edit_and_rollback() {
        let commands = Commands::new();
        let mut active = Hotkeys::new(Keys::default());
        let old = validate("F7", "F9", "", "").unwrap();
        let new = validate("F8", "F9", "", "").unwrap();
        bind(&commands, &mut active, old, |_, _| Ok(()))
            .unwrap()
            .unwrap()
            .commit();
        // Windows queued the session press before the tray processed the edit.
        let queued = active.id(1);
        let retired = active.id(0);
        let stop = (VK_F9 as isize) << 16;
        let replace = |old, new| {
            replace_with(
                old,
                new,
                |id| {
                    assert_ne!(id, queued, "unregistered the session shortcut");
                },
                |id, _| {
                    assert_ne!(id, queued, "re-registered the session shortcut");
                    true
                },
            )
        };
        let change = bind(&commands, &mut active, new, replace).unwrap();
        let temporary = active.id(0);
        assert!(matches!(
            hotkey_event(&active, change.as_ref(), queued as usize, stop),
            Some(Event::Toggle)
        ));
        commands.restore(change, || true).unwrap();
        let Some(Command::Restore(undo)) = commands.next() else {
            panic!("lost restoration")
        };
        undo.apply(&mut active, replace).unwrap();
        assert!(matches!(
            dispatch(&active, queued, VK_F9),
            Some(Event::Toggle)
        ));
        assert!(dispatch(&active, retired, VK_F7).is_none());
        assert!(dispatch(&active, temporary, VK_F8).is_none());
    }

    #[test]
    fn simultaneous_swap_preserves_other_registrations_even_if_recovery_fails() {
        use std::{cell::RefCell, collections::BTreeMap};

        let old = validate("F7", "F9", "F8", "").unwrap();
        let swapped = validate("F8", "F9", "F7", "").unwrap();
        for fail in [false, true] {
            let mut active = Hotkeys::new(old);
            let session = active.id(1);
            let registered = |set: Hotkeys| {
                set.keys
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, key)| Some((set.id(i), key?)))
                    .collect::<BTreeMap<_, _>>()
            };
            let live = RefCell::new(registered(active));
            let replace = |old, new: Hotkeys| {
                replace_with(
                    old,
                    new,
                    |id| {
                        assert_ne!(id, session);
                        assert!(live.borrow_mut().remove(&id).is_some());
                    },
                    |id, chord| {
                        let mut live = live.borrow_mut();
                        assert!(
                            !live.values().any(|key| *key == chord),
                            "chord still registered"
                        );
                        if fail && id == new.id(2) {
                            // Fail the second registration on both the attempt and rollback.
                            return false;
                        }
                        assert!(live.insert(id, chord).is_none());
                        true
                    },
                )
            };
            let change = bind(&Commands::new(), &mut active, swapped, replace);
            if fail {
                assert!(change.unwrap_err().contains("could not be restored"));
                assert_eq!(active.keys, validate("", "F9", "", "").unwrap());
            } else {
                change.unwrap().unwrap().commit();
                assert_eq!(active.keys, swapped);
                assert!(matches!(
                    dispatch(&active, active.id(0), VK_F8),
                    Some(Event::Save)
                ));
                assert!(matches!(
                    dispatch(&active, active.id(2), VK_F7),
                    Some(Event::Bookmark)
                ));
            }
            assert_eq!(live.into_inner(), registered(active));
            assert!(matches!(
                dispatch(&active, session, VK_F9),
                Some(Event::Toggle)
            ));
        }
    }

    #[test]
    fn delayed_save_gates_only_changed_hotkeys_in_event_order() -> Result<()> {
        use crate::storage::settings::{load_settings, store_settings};
        use clipp_protocol::Settings;

        for fail in [false, true] {
            let root = tempfile::tempdir()?;
            let path = root.path();
            let old = Settings {
                session_hotkey: "F9".into(),
                save_hotkey: "F7".into(),
                bookmark_hotkey: String::new(),
                ..Settings::default()
            };
            store_settings(path, &old)?;
            let mut active = Hotkeys::new(bindings(&old)?);
            let next = &Settings {
                session_hotkey: "F8".into(),
                ..old
            };
            if fail {
                std::fs::create_dir(path.join("settings.tmp"))?;
            }

            let commands = &Commands::new();
            let reply = commands.bind(bindings(next)?, Instant::now() + TIMEOUT, || true)?;
            let Some(Command::Bind(edit)) = commands.next() else {
                panic!("missing edit")
            };
            let (events, rx) = mpsc::sync_channel(32);
            let (release, delayed) = mpsc::channel();
            thread::scope(|scope| {
                let controller = scope.spawn(move || {
                    let undo = reply.recv_timeout(TIMEOUT).unwrap().unwrap().unwrap();
                    delayed.recv_timeout(TIMEOUT).unwrap();
                    let saved = store_settings(path, next);
                    assert_eq!(saved.is_err(), fail);
                    if saved.is_ok() {
                        undo.commit();
                    } else {
                        assert!(commands.restore(Some(undo), || false).is_err());
                    }
                });
                let change = edit.apply(&mut active, |_, _| Ok(())).unwrap();
                let press = |slot, key: u16| {
                    hotkey_event(
                        &active,
                        change.as_ref(),
                        active.id(slot) as usize,
                        (key as isize) << 16,
                    )
                };
                events.try_send(press(1, VK_F8).unwrap()).unwrap();
                events.try_send(press(0, VK_F7).unwrap()).unwrap();
                events.try_send(recorder_event(3).unwrap()).unwrap();
                events.try_send(press(1, VK_F8).unwrap()).unwrap();
                release.send(()).unwrap();
                controller.join().unwrap();
                // The owner has not processed a queued restoration yet.
                assert_eq!(press(1, VK_F8).is_none(), fail);
                assert!(matches!(press(0, VK_F7), Some(Event::Save)));
            });
            assert_eq!(
                load_settings(path)?.session_hotkey,
                if fail { "F9" } else { "F8" }
            );
            if fail {
                // A later request can retry F8 before the controller dequeues
                // the original presses. Its success cannot authorize those presses.
                let Some(Command::Restore(undo)) = commands.next() else {
                    panic!("lost restoration")
                };
                undo.apply(&mut active, |_, _| Ok(()))?;
                let retry = bind(commands, &mut active, bindings(next)?, |_, _| Ok(())).unwrap();
                std::fs::remove_dir(path.join("settings.tmp"))?;
                store_settings(path, next)?;
                retry.unwrap().commit();
            }
            let actions: Vec<_> = rx.try_iter().filter_map(Event::committed).collect();
            if fail {
                assert!(matches!(actions[..], [Event::Save, Event::Toggle]));
            } else {
                assert!(matches!(
                    actions[..],
                    [Event::Toggle, Event::Save, Event::Toggle, Event::Toggle]
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn failed_save_restores_before_later_edits_even_after_a_lost_wake() {
        let commands = Commands::new();
        let mut active = Hotkeys::new(keys("F9"));
        let undo = bind(&commands, &mut active, keys("F8"), |_, _| Ok(())).unwrap();
        let rejected = active.id(0);
        assert!(commands.restore(undo, || false).is_err());
        // A later edit times out before the owner can service either command.
        drop(commands.bind(keys("F7"), Instant::now(), || true).unwrap());
        let retry = commands
            .bind(keys("F8"), Instant::now() + TIMEOUT, || true)
            .unwrap();
        let Some(Command::Restore(undo)) = commands.next() else {
            panic!("lost restoration")
        };
        undo.apply(&mut active, |old, new| {
            assert_eq!((old.keys, new.keys), (keys("F8"), keys("F9")));
            Ok(())
        })
        .unwrap();
        assert!(dispatch(&active, rejected, VK_F8).is_none());
        let error = finish_bind(&commands, &mut active, retry, |_, new| {
            ensure!(new.keys != keys("F8"), "busy");
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error, "busy");
        assert_eq!(active.keys, keys("F9"));
    }

    #[test]
    fn in_flight_restoration_finishes_before_a_new_edit_even_on_failure() {
        for fails in [false, true] {
            let commands = Commands::new();
            let mut active = Hotkeys::new(keys("F9"));
            let undo = bind(&commands, &mut active, keys("F8"), |_, _| Ok(())).unwrap();
            commands.restore(undo, || true).unwrap();
            let Some(Command::Restore(undo)) = commands.next() else {
                panic!("lost restoration")
            };
            let mut next = None;
            let result = undo.apply(&mut active, |_, new| {
                assert_eq!(new.keys, keys("F9"));
                next = Some(
                    commands
                        .bind(keys("F7"), Instant::now() + TIMEOUT, || true)
                        .unwrap(),
                );
                ensure!(!fails, "busy");
                Ok(())
            });
            assert_eq!(result.is_err(), fails);
            assert_eq!(
                active.keys,
                if fails { Keys::default() } else { keys("F9") }
            );
            finish_bind(&commands, &mut active, next.unwrap(), |_, _| Ok(())).unwrap();
            assert_eq!(active.keys, keys("F7"));
            assert!(commands.next().is_none());
        }
    }

    #[test]
    fn superseded_restoration_leaves_a_newer_binding_alone() {
        let commands = Commands::new();
        let mut active = Hotkeys::new(keys("F9"));
        let undo = bind(&commands, &mut active, keys("F8"), |_, _| Ok(())).unwrap();
        bind(&commands, &mut active, keys("F7"), |_, _| Ok(())).unwrap();
        commands.restore(undo, || true).unwrap();
        let Some(Command::Restore(undo)) = commands.next() else {
            panic!("lost restoration")
        };
        undo.apply(&mut active, |_, _| panic!("overwrote a newer binding"))
            .unwrap();
        assert_eq!(active.keys, keys("F7"));
    }

    #[test]
    fn abandoned_session_presses_stay_stale_across_rollback_and_immediate_retry() {
        let previous = validate("", "F9", "", "").unwrap();
        let requested = validate("", "F8", "", "").unwrap();
        for restore_fails in [false, true] {
            let commands = Commands::new();
            let result = commands
                .bind(requested, Instant::now() + TIMEOUT, || true)
                .unwrap();
            let Some(Command::Bind(edit)) = commands.next() else {
                panic!("missing edit")
            };
            // Until the controller receives, a successful edit cannot be acknowledged.
            assert!(matches!(
                edit.reply.try_send(Ok(None)),
                Err(mpsc::TrySendError::Full(_))
            ));
            let mut receiver = Some(result);
            let mut active = Hotkeys::new(previous);
            let mut calls = Vec::new();
            let mut queued = VecDeque::new();
            let notice = edit.apply(&mut active, |_, new| {
                calls.push(new.keys);
                if let Some(waiting) = receiver.take() {
                    queued.extend([new.id(1); 2]);
                    assert_eq!(
                        waiting.recv_timeout(Duration::ZERO),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    );
                } else if restore_fails {
                    anyhow::bail!("busy");
                }
                Ok(())
            });
            assert_eq!(calls, [requested, previous]);
            assert_eq!(
                active.keys,
                if restore_fails {
                    Keys::default()
                } else {
                    previous
                }
            );
            assert_eq!(notice.is_err(), restore_fails);
            // The pump handles only one Windows message between edits.
            assert!(dispatch(&active, queued.pop_front().unwrap(), VK_F8).is_none());
            bind(&commands, &mut active, requested, |_, new| {
                queued.push_back(new.id(1));
                Ok(())
            })
            .unwrap();
            assert!(dispatch(&active, queued.pop_front().unwrap(), VK_F8).is_none());
            assert!(matches!(
                dispatch(&active, queued.pop_front().unwrap(), VK_F8),
                Some(Event::Toggle)
            ));
        }
    }

    #[test]
    fn registration_ids_wrap_only_after_drain_with_room_for_rollback() {
        let commands = Commands::new();
        let mut active = Hotkeys::new(keys("F7"));
        let requested = keys("F8");
        while let Some((new, restored)) = active.edit(requested) {
            assert!(active.id(0) < new.id(0) && new.id(0) < restored.id(0));
            assert!(restored.id(0) <= 0xbfff);
            if restored.edit(requested).is_none() {
                let undo = bind(&commands, &mut active, requested, |_, _| Ok(()))
                    .unwrap()
                    .unwrap();
                assert!(active.edit(keys("F7")).is_none());
                undo.apply(&mut active, |_, _| Ok(())).unwrap();
                assert_eq!(active, restored);
                break;
            }
            active = restored;
        }
        let last = active.id(0);
        let error = bind(&commands, &mut active, requested, |_, _| {
            panic!("exhaustion must leave the active registrations alone")
        })
        .unwrap_err();
        assert_eq!(error, "Tray is unavailable");
        assert!(matches!(dispatch(&active, last, VK_F7), Some(Event::Save)));
        active.queue_drained();
        let error = bind(&commands, &mut active, requested, |_, new| {
            ensure!(new.keys != requested, "busy");
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error, "busy");
        assert!(active.id(0) < last);
        assert!(dispatch(&active, last, VK_F7).is_none());
        assert!(matches!(
            dispatch(&active, active.id(0), VK_F7),
            Some(Event::Save)
        ));
    }

    #[test]
    fn registration_errors_report_failed_restoration_and_clear_inactive_keys() {
        // F8 can already have posted a message when the second registration fails.
        let requested = validate("F8", "F9", "", "").unwrap();
        for restore_fails in [false, true] {
            let mut active = Hotkeys::new(keys("F7"));
            let mut calls = Vec::new();
            let error = bind(&Commands::new(), &mut active, requested, |_, new| {
                calls.push(new);
                ensure!(new.keys != requested, "busy");
                ensure!(!restore_fails, "restore failed");
                Ok(())
            })
            .unwrap_err();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0].keys, requested);
            assert_eq!(calls[1].keys, keys("F7"));
            assert!(dispatch(&active, calls[0].id(0), VK_F8).is_none());
            if restore_fails {
                assert_eq!(active.keys, Keys::default());
                assert_eq!(error, "busy; previous shortcuts could not be restored");
            } else {
                assert_eq!(active.keys, keys("F7"));
                assert!(matches!(
                    dispatch(&active, calls[1].id(0), VK_F7),
                    Some(Event::Save)
                ));
                assert_eq!(error, "busy");
            }
        }
    }

    #[test]
    fn stop_survives_a_lost_wake_and_a_menu_opening_during_cancel() {
        let commands = Commands::new();
        commands.notify("saved", || true);
        commands.notify("error", || true);
        let mut attempts = 0;
        let cancels = Cell::new(0);
        commands.stop(
            || {
                attempts += 1;
                attempts > 1
            },
            || cancels.set(cancels.get() + 1),
            || {
                match cancels.get() {
                    1 => {}
                    2 => {
                        assert!(matches!(commands.next(), Some(Command::Notice(s)) if s == "saved"))
                    }
                    3 => {
                        assert!(
                            matches!(commands.next(), Some(Command::Notice(s)) if s == "error")
                        );
                        assert!(matches!(commands.next(), Some(Command::Stop)));
                    }
                    _ => panic!("wake after shutdown"),
                }
                true
            },
        );
        assert_eq!((attempts, cancels.get()), (2, 3));
        assert!(commands.next().is_none());
    }

    #[test]
    fn owner_exit_releases_the_waiter_and_retires_the_window() {
        let commands = Commands::new();
        let deadline = Instant::now() + TIMEOUT;
        let result = commands.bind(keys("F8"), deadline, || true).unwrap();
        commands.disconnect();
        assert_eq!(result.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert!(
            commands
                .bind(keys("F9"), deadline, || panic!("retired"))
                .is_err()
        );
        commands.stop(
            || panic!("retired"),
            || panic!("retired"),
            || panic!("already stopped"),
        );
    }
}
