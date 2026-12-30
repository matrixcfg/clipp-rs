#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

slint::include_modules!();

mod app;
mod diagnostics;
mod features;
mod platform;

fn main() -> anyhow::Result<()> {
    app::run()
}

#[cfg(test)]
use slint::{
    ComponentHandle, LogicalPosition,
    platform::{PointerEventButton, WindowEvent},
};

#[cfg(test)]
impl Dashboard {
    fn press_key(&self, key: impl Into<slint::SharedString>) {
        let text = key.into();
        self.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        self.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    }

    fn click_at(&self, x: f32, y: f32) {
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        self.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        self.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
    }

    fn move_and_click(&self, x: f32, y: f32) {
        self.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x, y),
        });
        self.click_at(x, y);
    }
}

#[cfg(test)]
fn test_dashboard() -> anyhow::Result<Dashboard> {
    let start = std::time::Instant::now();
    test_dashboard_with_clock(move || start.elapsed())
}

#[cfg(test)]
fn test_dashboard_with_clock(
    clock: impl Fn() -> std::time::Duration + 'static,
) -> anyhow::Result<Dashboard> {
    test_platform(clock)?;
    Ok(Dashboard::new()?)
}

#[cfg(test)]
fn test_platform(clock: impl Fn() -> std::time::Duration + 'static) -> anyhow::Result<()> {
    use slint::platform::{
        Platform, PlatformError, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    };
    use std::rc::Rc;
    struct Headless(
        Rc<MinimalSoftwareWindow>,
        Box<dyn Fn() -> std::time::Duration>,
    );
    impl Platform for Headless {
        fn duration_since_start(&self) -> std::time::Duration {
            (self.1)()
        }
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
            Ok(self.0.clone())
        }
    }
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window, Box::new(clock))))?;
    Ok(())
}

#[cfg(test)]
fn save_snapshot(
    path: impl AsRef<std::path::Path>,
    frame: &slint::SharedPixelBuffer<slint::Rgba8Pixel>,
) -> image::ImageResult<()> {
    image::save_buffer(
        path,
        frame.as_bytes(),
        frame.width(),
        frame.height(),
        image::ColorType::Rgba8,
    )
}
