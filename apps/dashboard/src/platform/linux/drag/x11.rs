use anyhow::Result;
use std::{
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};
use x11rb::{
    CURRENT_TIME, NONE,
    connection::Connection,
    protocol::{Event, xproto::*},
    wrapper::ConnectionExt as _,
};

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        XdndAware, XdndEnter, XdndLeave, XdndPosition, XdndStatus, XdndDrop, XdndFinished,
        XdndSelection, XdndActionList, XdndActionCopy, uri: b"text/uri-list",
    }
}

pub(super) fn drag(uri: &str, release: Receiver<()>) -> Result<()> {
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let atoms = Atoms::new(&conn)?.reply()?;
    let source = conn.generate_id()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        source,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::default(),
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        source,
        atoms.XdndAware,
        AtomEnum::ATOM,
        &[5],
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        source,
        atoms.XdndActionList,
        AtomEnum::ATOM,
        &[atoms.XdndActionCopy],
    )?;
    conn.set_selection_owner(source, atoms.XdndSelection, CURRENT_TIME)?;
    let send = |window, kind, data: [u32; 5]| {
        let event = ClientMessageEvent::new(32, window, kind, data);
        conn.send_event(false, window, EventMask::NO_EVENT, event)?
            .ignore_error();
        conn.flush()
    };
    // A window manager can wrap the client in a frame without Xdnd support.
    let destination = |mut window: Window| -> Result<(Window, u32)> {
        while window != NONE {
            let aware = conn
                .get_property(false, window, atoms.XdndAware, AtomEnum::ATOM, 0, 1)?
                .reply()?;
            if let Some(version) = aware.value32().and_then(|mut values| values.next())
                && version >= 3
            {
                return Ok((window, version.min(5)));
            }
            window = conn.query_pointer(window)?.reply()?.child;
        }
        Ok((NONE, 0))
    };
    let mut target = NONE;
    let mut accepted = false;
    let mut dropped: Option<Instant> = None;
    loop {
        while let Some(event) = conn.poll_for_event()? {
            match event {
                Event::ClientMessage(msg) if msg.data.as_data32()[0] == target => {
                    if msg.type_ == atoms.XdndFinished {
                        return Ok(());
                    }
                    if msg.type_ == atoms.XdndStatus {
                        let data = msg.data.as_data32();
                        accepted = data[1] & 1 != 0 && data[4] == atoms.XdndActionCopy;
                    }
                }
                Event::SelectionRequest(req) if req.selection == atoms.XdndSelection => {
                    let property = if req.target == atoms.uri {
                        conn.change_property8(
                            PropMode::REPLACE,
                            req.requestor,
                            req.property,
                            req.target,
                            uri.as_bytes(),
                        )?;
                        req.property
                    } else {
                        NONE
                    };
                    conn.send_event(
                        false,
                        req.requestor,
                        EventMask::NO_EVENT,
                        SelectionNotifyEvent {
                            response_type: SELECTION_NOTIFY_EVENT,
                            sequence: 0,
                            time: req.time,
                            requestor: req.requestor,
                            selection: req.selection,
                            target: req.target,
                            property,
                        },
                    )?;
                    conn.flush()?;
                }
                Event::SelectionClear(_) => return Ok(()),
                _ => {}
            }
        }
        // The target may request the URI only after the mouse has been released.
        if let Some(start) = dropped {
            if start.elapsed() > Duration::from_secs(5) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let pointer = conn.query_pointer(root)?.reply()?;
        let (window, version) = destination(pointer.child)?;
        if window != target {
            if target != NONE {
                send(target, atoms.XdndLeave, [source, 0, 0, 0, 0])?;
            }
            target = window;
            accepted = false;
            if target != NONE {
                send(
                    target,
                    atoms.XdndEnter,
                    [source, version << 24, atoms.uri, 0, 0],
                )?;
            }
        }
        if target != NONE {
            let point = (pointer.root_x as u32) << 16 | u32::from(pointer.root_y as u16);
            send(
                target,
                atoms.XdndPosition,
                [source, 0, point, CURRENT_TIME, atoms.XdndActionCopy],
            )?;
        }
        match release.recv_timeout(Duration::from_millis(16)) {
            Err(RecvTimeoutError::Timeout) if pointer.mask.contains(KeyButMask::BUTTON1) => {}
            Ok(())
                if accepted
                    && destination(conn.query_pointer(root)?.reply()?.child)?.0 == target =>
            {
                send(target, atoms.XdndDrop, [source, 0, CURRENT_TIME, 0, 0])?;
                dropped = Some(Instant::now());
            }
            _ => {
                if target != NONE {
                    send(target, atoms.XdndLeave, [source, 0, 0, 0, 0])?;
                }
                return Ok(());
            }
        }
    }
}
