use super::*;
use crate::platform::client::{ActiveRender, Update};
use clipp_protocol::Command;
use serde_json::{Value, json};
use std::{cell::Cell, rc::Rc, sync::mpsc};

struct Fixture {
    ui: Dashboard,
    app: Rc<RefCell<App>>,
    jobs: mpsc::Receiver<Job>,
    updates: mpsc::Sender<Update>,
    active: RefCell<Option<ActiveRender>>,
    cancelled: RefCell<Vec<(u32, u64)>>,
}

impl Fixture {
    fn new() -> anyhow::Result<Self> {
        let ui = crate::test_dashboard()?;
        let (tx, jobs) = mpsc::sync_channel(1);
        let (updates, rx) = mpsc::channel();
        let app = crate::app::bind_dashboard(&ui, None, tx, rx);
        ui.set_connected(true);
        app.borrow_mut().render.sequence = || None;
        app.borrow_mut().render.copy_file = |_| panic!("unexpected clipboard write");
        let fixture = Self {
            ui,
            app,
            jobs,
            updates,
            active: RefCell::default(),
            cancelled: RefCell::default(),
        };
        fixture.edit("source");
        Ok(fixture)
    }

    fn edit(&self, id: &str) {
        let mut app = self.app.borrow_mut();
        app.close_editor(&self.ui);
        app.selected = Some(
            serde_json::from_value(json!({
                "id": id, "title": id, "kind": "clip", "path": "fixture.mp4",
                "duration_ms": 1000, "bytes": 1, "created_ms": 0
            }))
            .unwrap(),
        );
        app.start_editor(&self.ui, None, 0);
        self.ui.global::<Editor>().set_ready(true);
    }

    fn cancel(&self, pid: u32, token: u64) -> anyhow::Result<()> {
        self.cancelled.borrow_mut().push((pid, token));
        Ok(())
    }

    fn check_cancel(&self) {
        self.active.borrow().as_ref().unwrap().check_cancel(
            |pid, token| self.cancel(pid, token),
            |update| self.updates.send(update).unwrap(),
        );
    }

    fn submit(&self, request: impl FnOnce(&Command) -> anyhow::Result<Value>) {
        let Job::Render(edit, handle) = self.jobs.try_recv().unwrap() else {
            panic!("expected a render");
        };
        *self.active.borrow_mut() = handle.submit(
            edit,
            request,
            |pid, token| self.cancel(pid, token),
            |update| self.updates.send(update).unwrap(),
        );
    }

    fn accept(&self) {
        self.submit(|cmd| {
            assert!(matches!(cmd, Command::Render { .. }));
            Ok(json!({"pid": 7, "token": 42}))
        });
        self.ui.invoke_dispatch();
    }

    fn status(&self, state: RenderState) {
        self.app
            .borrow_mut()
            .render_status(&self.ui, 7, Some(RenderStatus { token: 42, state }));
    }
}

#[test]
fn early_cancel_is_scoped_to_one_render() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let editor = f.ui.global::<Editor>();
    editor.invoke_save();
    assert!(editor.get_rendering());
    editor.invoke_cancel();
    f.submit(|_| panic!("cancelled while queued"));
    f.ui.invoke_dispatch();
    assert!(!editor.get_rendering());
    assert_eq!(editor.get_result(), "Render cancelled");

    editor.invoke_save();
    f.submit(|_| {
        editor.invoke_cancel();
        anyhow::bail!("queue full")
    });
    assert!(matches!(f.jobs.try_recv()?, Job::CheckRenderCancel));
    f.ui.invoke_dispatch();
    assert!(!editor.get_rendering());
    assert_eq!(editor.get_result(), "queue full");

    editor.invoke_save();
    f.submit(|cmd| {
        assert!(matches!(cmd, Command::Render { .. }));
        editor.invoke_cancel();
        editor.invoke_cancel();
        editor.invoke_close();
        Ok(json!({"pid": 7, "token": 42}))
    });
    // The worker must honour the click even if the UI never drains the reply.
    assert_eq!(*f.cancelled.borrow(), [(7, 42)]);
    assert!(matches!(f.jobs.try_recv()?, Job::CheckRenderCancel));
    f.check_cancel();
    assert_eq!(*f.cancelled.borrow(), [(7, 42)]);
    f.ui.invoke_dispatch();
    f.status(RenderState::Cancelled);
    f.edit("next");
    editor.invoke_save();
    f.submit(|cmd| {
        assert!(matches!(cmd, Command::Render { .. }));
        Ok(json!({"pid": 7, "token": 43}))
    });
    // The recorder replied but the UI has not dispatched the update. A full
    // queue drops the wakeup, so the next unrelated job must suffice.
    f.ui.set_message(Default::default());
    f.app.borrow().jobs.try_send(Job::Sources).unwrap();
    editor.invoke_cancel();
    assert!(matches!(f.jobs.try_recv()?, Job::Sources));
    f.check_cancel();
    assert_eq!(*f.cancelled.borrow(), [(7, 42), (7, 43)]);
    assert!(f.ui.get_message().is_empty());
    Ok(())
}

#[test]
fn completed_copy_survives_editor_close_and_belongs_to_the_source_only() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let editor = f.ui.global::<Editor>();
    editor.invoke_copy();
    editor.invoke_close();
    f.accept();
    f.status(RenderState::Clipboard("trim.mp4".into()));
    assert_eq!(f.ui.get_message(), "Your file is ready to copy.");
    f.edit("other");
    assert!(!editor.get_copy_ready());
    editor.invoke_copy_last();
    f.edit("source");
    assert!(editor.get_copy_ready());
    assert_eq!(editor.get_result(), "Your file is ready to copy.");
    f.app.borrow_mut().render.copy_file = |_| false;
    editor.invoke_copy_last();
    assert!(editor.get_error() && editor.get_copy_ready());
    f.app.borrow_mut().render.copy_file = |path| path == Path::new("trim.mp4");
    editor.invoke_copy_last();
    assert!(!editor.get_copy_ready() && editor.get_result().is_empty());
    f.edit("source");
    assert!(!editor.get_copy_ready());
    Ok(())
}

#[test]
fn changed_clipboard_or_foreign_status_never_triggers_a_write() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let editor = f.ui.global::<Editor>();
    f.app.borrow_mut().render.sequence = || Some(8);
    editor.invoke_copy();
    f.accept();
    f.edit("other");
    f.app.borrow_mut().render.sequence = || Some(9);
    f.status(RenderState::Clipboard("trim.mp4".into()));
    assert!(!editor.get_copy_ready() && editor.get_result().is_empty());
    f.edit("source");
    assert!(editor.get_copy_ready());

    f.edit("other");
    editor.invoke_copy();
    f.accept();
    f.app.borrow_mut().render_status(
        &f.ui,
        8,
        Some(RenderStatus {
            token: 42,
            state: RenderState::Clipboard("foreign.mp4".into()),
        }),
    );
    assert!(editor.get_error() && !editor.get_copy_ready());
    f.status(RenderState::Clipboard("late.mp4".into()));
    assert!(!editor.get_copy_ready());
    editor.invoke_copy();
    f.accept();
    editor.invoke_cancel();
    assert!(matches!(f.jobs.try_recv()?, Job::CheckRenderCancel));
    f.check_cancel();
    assert_eq!(*f.cancelled.borrow(), [(7, 42)]);
    f.status(RenderState::Clipboard("published.mp4".into()));
    assert!(editor.get_copy_ready());
    Ok(())
}

#[test]
fn rejected_or_cancelled_replacements_leave_the_previous_action_usable() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let editor = f.ui.global::<Editor>();
    editor.invoke_copy();
    f.accept();
    f.status(RenderState::Clipboard("previous.mp4".into()));
    editor.invoke_save();
    f.submit(|_| anyhow::bail!("recorder busy"));
    f.ui.invoke_dispatch();
    assert_eq!(f.ui.get_message(), "recorder busy");
    assert!(editor.get_copy_ready());
    assert_eq!(editor.get_result(), "Your file is ready to copy.");
    f.app.borrow_mut().render.copy_file = |path| path == Path::new("previous.mp4");
    editor.invoke_copy_last();
    assert!(!editor.get_copy_ready());

    editor.invoke_save();
    f.accept();
    f.status(RenderState::Saved("previous".into()));
    editor.invoke_copy();
    editor.invoke_cancel();
    f.submit(|_| panic!("cancelled before submission"));
    f.ui.invoke_dispatch();
    assert_eq!(f.ui.get_message(), "Render cancelled");
    assert!(editor.get_saved());
    editor.invoke_copy();
    f.accept();
    f.status(RenderState::Cancelled);
    f.edit("source");
    editor.invoke_open_saved();
    assert!(matches!(f.jobs.try_recv()?, Job::Detail { id, .. } if id == "previous"));
    Ok(())
}

#[test]
fn unchanged_clipboard_allows_one_copy_for_the_acknowledged_render() -> anyhow::Result<()> {
    thread_local! { static WRITES: Cell<u32> = const { Cell::new(0) }; }
    let f = Fixture::new()?;
    let editor = f.ui.global::<Editor>();
    let result = || RenderState::Clipboard("trim.mp4".into());
    f.app.borrow_mut().render.sequence = || Some(8);
    f.status(result());
    editor.invoke_copy();
    f.status(result());
    f.accept();
    f.status(RenderState::Running(50));
    assert_eq!(editor.get_progress(), 50);
    editor.invoke_close();
    f.app.borrow_mut().render.copy_file = |path| {
        assert_eq!(path, Path::new("trim.mp4"));
        WRITES.set(WRITES.get() + 1);
        true
    };
    f.status(result());
    f.status(result());
    assert_eq!(WRITES.get(), 1);
    f.edit("source");
    assert!(!editor.get_copy_ready() && !editor.get_rendering());
    Ok(())
}

#[test]
fn open_saved_retries_after_queue_and_detail_failures() -> anyhow::Result<()> {
    let f = Fixture::new()?;
    let editor = f.ui.global::<Editor>();
    editor.invoke_save();
    f.accept();
    f.status(RenderState::Saved("saved".into()));
    assert!(editor.get_saved());
    f.app.borrow().jobs.try_send(Job::Sources).unwrap();
    editor.invoke_open_saved();
    assert!(matches!(f.jobs.try_recv()?, Job::Sources));
    assert!(f.ui.get_message().contains("busy"));
    editor.invoke_open_saved();
    let Job::Detail { id, token } = f.jobs.try_recv()? else {
        panic!("expected retry")
    };
    assert_eq!(id, "saved");
    f.updates.send(Update::Detail {
        token,
        result: Err("offline".into()),
    })?;
    f.ui.invoke_dispatch();
    assert_eq!(f.ui.get_message(), "offline");
    assert!(editor.get_active() && editor.get_saved());
    editor.invoke_open_saved();
    assert!(
        matches!(f.jobs.try_recv()?, Job::Detail {id, token: next} if id == "saved" && next != token)
    );
    Ok(())
}
