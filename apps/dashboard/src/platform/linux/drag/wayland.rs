use crate::Dashboard;
use anyhow::{Context, Result, bail};
use slint::{
    ComponentHandle, Timer, TimerMode,
    winit_030::winit::raw_window_handle::{
        HasDisplayHandle, RawDisplayHandle, WaylandWindowHandle,
    },
};
use std::{cell::RefCell, io::Write, rc::Rc, time::Duration};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::{Backend, ObjectId},
    delegate_noop, event_created_child,
    protocol::{
        wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_pointer,
        wl_registry, wl_seat, wl_surface::WlSurface,
    },
};

pub(crate) struct Source {
    events: Rc<RefCell<(EventQueue<State>, State)>>,
    surface: WlSurface,
    _window: slint::WindowHandle,
}

#[derive(Default)]
struct State {
    manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    press: Option<(wl_seat::WlSeat, u32)>,
    timer: Timer,
}

impl Source {
    pub fn new(ui: &Dashboard, surface: WaylandWindowHandle) -> Result<Self> {
        let window = ui.window().window_handle();
        let RawDisplayHandle::Wayland(display) = window.display_handle()?.as_raw() else {
            bail!("No Wayland display")
        };
        // Winit owns both proxies. Keep the window alive and dispatch only our own queue.
        let (backend, id) = unsafe {
            (
                Backend::from_foreign_display(display.display.as_ptr().cast()),
                ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast())?,
            )
        };
        let conn = Connection::from_backend(backend);
        let surface = WlSurface::from_id(&conn, id)?;
        let queue = conn.new_event_queue();
        conn.display().get_registry(&queue.handle(), ());
        queue.flush()?;
        Ok(Self {
            events: Rc::new(RefCell::new((queue, State::default()))),
            surface,
            _window: window,
        })
    }

    pub fn dispatch(&self) {
        let (queue, state) = &mut *self.events.borrow_mut();
        let _ = queue.dispatch_pending(state);
    }

    pub fn start(&self, ui: &Dashboard, uri: String) -> Result<()> {
        let (queue, state) = &mut *self.events.borrow_mut();
        let manager = state.manager.as_ref().context("No data device manager")?;
        let (seat, serial) = state.press.take().context("No pointer press")?;
        let handle = queue.handle();
        let device = manager.get_data_device(&seat, &handle, ());
        let source = manager.create_data_source(&handle, uri);
        source.offer("text/uri-list".into());
        source.set_actions(wl_data_device_manager::DndAction::Copy);
        device.start_drag(Some(&source), &self.surface, None, serial);
        device.release();
        queue.flush()?;

        // While the compositor owns the pointer, winit may send no window events.
        let events = Rc::downgrade(&self.events);
        let weak = ui.as_weak();
        state
            .timer
            .start(TimerMode::Repeated, Duration::from_millis(16), move || {
                let Some(events) = events.upgrade() else {
                    return;
                };
                let (queue, state) = &mut *events.borrow_mut();
                if queue.dispatch_pending(state).is_err() || !source.is_alive() {
                    state.timer.stop();
                    if let Some(ui) = weak.upgrade() {
                        ui.window()
                            .dispatch_event(slint::platform::WindowEvent::PointerExited);
                    }
                }
            });
        Ok(())
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        q: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_data_device_manager" if version >= 3 => {
                    state.manager = Some(registry.bind(name, 3, q, ()))
                }
                "wl_seat" => {
                    registry.bind::<wl_seat::WlSeat, _, _>(name, 1, q, ());
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        q: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
            && caps.contains(wl_seat::Capability::Pointer)
        {
            seat.get_pointer(q, seat.clone());
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, wl_seat::WlSeat> for State {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        seat: &wl_seat::WlSeat,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_pointer::Event::Button {
            serial,
            button: 0x110,
            state: button,
            ..
        } = event
        {
            state.press = (button == WEnum::Value(wl_pointer::ButtonState::Pressed))
                .then(|| (seat.clone(), serial));
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, String> for State {
    fn event(
        _: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        uri: &String,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } if mime_type == "text/uri-list" => {
                let uri = uri.clone();
                let _ = std::thread::Builder::new().spawn(move || {
                    let _ = std::fs::File::from(fd).write_all(uri.as_bytes());
                });
            }
            wl_data_source::Event::Cancelled | wl_data_source::Event::DndFinished => {
                source.destroy()
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_device::Event::DataOffer { id } = event {
            id.destroy();
        }
    }
    event_created_child!(State, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ())
    ]);
}

delegate_noop!(State: ignore wl_data_offer::WlDataOffer);
delegate_noop!(State: wl_data_device_manager::WlDataDeviceManager);
