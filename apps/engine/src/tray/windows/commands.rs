use super::{Hotkeys, Keys};
use anyhow::{Context, Result, ensure};
use std::{
    collections::VecDeque,
    sync::{Mutex, mpsc},
    time::Instant,
};

pub(super) enum Command {
    Bind(Edit),
    Restore(Rollback),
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
        rollback: Option<Rollback>,
        wake: impl FnOnce() -> bool,
    ) -> Result<()> {
        let Some(rollback) = rollback else {
            return Ok(());
        };
        let mut pending = self.0.lock().unwrap();
        let queue = pending.as_mut().context("Tray is unavailable")?;
        // The controller submits compensation before accepting another edit.
        // Keep it pending even if the wake fails. No caller needs to wait for it.
        queue.push_front(Command::Restore(rollback));
        ensure!(wake(), "Tray is unavailable");
        Ok(())
    }

    pub(super) fn restoring(&self, active: &Hotkeys) -> bool {
        let pending = self.0.lock().unwrap();
        matches!(
            pending.as_ref().and_then(VecDeque::front),
            Some(Command::Restore(undo)) if undo.rejected == active.id_block
        )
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

type BindResult = Result<Option<Rollback>, String>;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Rollback {
    rejected: usize,
    previous: Hotkeys,
}

impl Rollback {
    pub(super) fn apply(
        mut self,
        active: &mut Hotkeys,
        replace: impl FnOnce(Hotkeys, Hotkeys) -> Result<()>,
    ) -> Result<()> {
        if active.id_block != self.rejected {
            return Ok(());
        }
        // The Windows queue may have drained while settings were being saved.
        self.previous.changes_since_drain = active.changes_since_drain + 1;
        let result = replace(*active, self.previous);
        *active = self.previous;
        if result.is_err() {
            active.keys = Keys::default();
        }
        result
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
    ) -> Option<String> {
        if self.expired() {
            return None;
        }
        if self.keys == active.keys {
            let _ = self.reply.send(Ok(None));
            return None;
        }
        let Some((new, restored)) = active.edit(self.keys) else {
            let _ = self.reply.send(Err("Tray is unavailable".into()));
            return None;
        };
        let rollback = || Rollback {
            rejected: new.id_block,
            previous: restored,
        };
        let result = replace(*active, new);
        *active = new;
        let error = match result {
            Ok(()) if !self.expired() && self.reply.send(Ok(Some(rollback()))).is_ok() => {
                return None;
            }
            Ok(()) => None,
            Err(error) => Some(error.to_string()),
        };
        if rollback().apply(active, replace).is_err() {
            let error = error.unwrap_or_else(|| "Shortcut edit timed out".into());
            let message = format!("{error}; previous shortcuts could not be restored");
            if let Err(mpsc::SendError(Err(message))) = self.reply.send(Err(message)) {
                return Some(message);
            }
        } else if let Some(error) = error {
            let _ = self.reply.send(Err(error));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tray::{validate, windows::hotkey_action};
    use std::{cell::Cell, thread, time::Duration};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_F7, VK_F8};

    const TIMEOUT: Duration = Duration::from_secs(3);

    fn keys(save: &str) -> Keys {
        validate(save, "", "", "").unwrap()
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
            assert_eq!(edit.apply(active, replace), None);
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
        edit.apply(&mut active, |_, _| panic!("expired edit applied"));
        assert_eq!(active.keys, keys("F7"));
        expire();
        bind(&commands, &mut active, keys("F9"), |_, _| Ok(())).unwrap();
        assert_eq!(active.keys, keys("F9"));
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
        assert!(commands.restoring(&active));
        let Some(Command::Restore(undo)) = commands.next() else {
            panic!("lost restoration")
        };
        undo.apply(&mut active, |old, new| {
            assert_eq!((old.keys, new.keys), (keys("F8"), keys("F9")));
            Ok(())
        })
        .unwrap();
        assert!(!commands.restoring(&active));
        assert_eq!(
            hotkey_action(&active, rejected as usize, (VK_F8 as isize) << 16),
            0
        );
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
        assert!(!commands.restoring(&active));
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
        let f8 = (VK_F8 as isize) << 16;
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
                    queued.extend([new.id(1) as usize; 2]);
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
            assert_eq!(notice.is_some(), restore_fails);
            // The pump handles only one Windows message between edits.
            assert_eq!(hotkey_action(&active, queued.pop_front().unwrap(), f8), 0);
            bind(&commands, &mut active, requested, |_, new| {
                queued.push_back(new.id(1) as usize);
                Ok(())
            })
            .unwrap();
            assert_eq!(hotkey_action(&active, queued.pop_front().unwrap(), f8), 0);
            assert_eq!(hotkey_action(&active, queued.pop_front().unwrap(), f8), 3);
        }
    }

    #[test]
    fn registration_ids_wrap_only_after_drain_with_room_for_rollback() {
        let commands = Commands::new();
        let mut active = Hotkeys::new(keys("F7"));
        let requested = keys("F8");
        while let Some((new, restored)) = active.edit(requested) {
            assert!(active.id(5) < new.id(0) && new.id(5) < restored.id(0));
            assert!(restored.id(5) <= 0xbfff);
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
        let f7 = (VK_F7 as isize) << 16;
        assert_eq!(hotkey_action(&active, last as usize, f7), 2);
        active.queue_drained();
        let error = bind(&commands, &mut active, requested, |_, new| {
            ensure!(new.keys != requested, "busy");
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error, "busy");
        assert!(active.id(0) < last);
        assert_eq!(hotkey_action(&active, last as usize, f7), 0);
        assert_eq!(hotkey_action(&active, active.id(0) as usize, f7), 2);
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
            assert_eq!(
                hotkey_action(&active, calls[0].id(0) as usize, (VK_F8 as isize) << 16),
                0
            );
            if restore_fails {
                assert_eq!(active.keys, Keys::default());
                assert_eq!(error, "busy; previous shortcuts could not be restored");
            } else {
                assert_eq!(active.keys, keys("F7"));
                assert_eq!(
                    hotkey_action(&active, calls[1].id(0) as usize, (VK_F7 as isize) << 16),
                    2
                );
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
