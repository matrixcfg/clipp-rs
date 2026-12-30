//! Player-only entry point. No dashboard client, instance lock or library polling.
use crate::{
    QuickPreview, Store, Theme,
    platform::player::{PlaybackRuntime, Player},
};
use anyhow::{Result, ensure};
use clipp_protocol::ClipPreview;
use slint::{
    ComponentHandle, Timer, TimerMode,
    winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent},
};
use std::{
    cell::RefCell,
    io::{self, BufRead, Read},
    path::Path,
    rc::Rc,
    time::Duration,
};

fn next_clip(input: &mut impl BufRead) -> Result<ClipPreview> {
    let mut line = Vec::new();
    input
        .take(clipp_protocol::MAX_FRAME as u64)
        .read_until(b'\n', &mut line)?;
    ensure!(line.last() == Some(&b'\n'), "Missing preview request");
    Ok(serde_json::from_slice(&line)?)
}

pub(super) fn run() -> Result<()> {
    let mut input = io::BufReader::new(io::stdin());
    let first = next_clip(&mut input)?;
    #[cfg(windows)]
    let _com = crate::platform::ComApartment::init()?;
    let backend = super::backend(false);
    #[cfg(target_os = "linux")]
    let backend = if let Some(token) = first.activation_token.clone() {
        use slint::winit_030::winit::{
            platform::startup_notify::WindowAttributesExtStartupNotify, window::ActivationToken,
        };
        backend.with_winit_window_attributes_hook(move |attrs| {
            attrs.with_activation_token(ActivationToken::from_raw(token.clone()))
        })
    } else {
        backend
    };
    backend.select()?;
    let ui = QuickPreview::new()?;
    bind(&ui);
    ui.global::<Theme>().set_selected(first.theme as i32);
    // winit may defer creating the native playback surface until the event loop runs.
    let weak = ui.as_weak();
    let mut pending = Some((first, input));
    ui.window().on_winit_window_event(move |window, event| {
        if let Some(ui) = weak.upgrade() {
            if window.has_winit_window()
                && let Some((clip, input)) = pending.take()
            {
                activate(&ui, clip);
                listen(&ui, input);
            }
            if matches!(event, WindowEvent::CursorMoved { .. }) {
                wake_controls(&ui);
            }
        }
        EventResult::Propagate
    });
    ui.run()?;
    Ok(())
}

// The recorder keeps stdin open for subsequent activations. EOF also handles
// recorder shutdown without a heartbeat or a second local server.
fn listen(ui: &QuickPreview, mut input: io::BufReader<io::Stdin>) {
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        while let Ok(clip) = next_clip(&mut input) {
            if weak
                .upgrade_in_event_loop(move |ui| activate(&ui, clip))
                .is_err()
            {
                return;
            }
        }
        let _ = slint::quit_event_loop();
    });
}

fn wake_controls(ui: &QuickPreview) {
    let store = ui.global::<Store>();
    store.set_fullscreen_pointer(store.get_fullscreen_pointer().wrapping_add(1));
}

fn activate(ui: &QuickPreview, clip: ClipPreview) {
    wake_controls(ui);
    ui.global::<Theme>().set_selected(clip.theme as i32);
    #[cfg(windows)]
    crate::platform::frame::refresh_colors(ui);
    let store = ui.global::<Store>();
    store.set_muted(clip.muted);
    store.set_playback_volume(i32::from(clip.volume.min(100)));
    ui.window().set_minimized(false);
    ui.window().with_winit_window(|w| {
        w.set_theme(Some(slint::winit_030::winit::window::Theme::Dark));
        w.focus_window();
        // Wayland only accepts a startup token when creating the surface.
        #[cfg(target_os = "linux")]
        if !ui.get_clip_path().is_empty()
            && !w.has_focus()
            && std::env::var_os("WAYLAND_DISPLAY").is_some()
        {
            w.request_user_attention(Some(
                slint::winit_030::winit::window::UserAttentionType::Informational,
            ));
        }
    });
    ui.set_clip_path(clip.path.to_string_lossy().as_ref().into());
    store.invoke_retry_playback();
}

enum Action {
    Open,
    Refresh,
    Toggle,
    Seek(f32),
    Volume(i32),
    Mute,
}

#[derive(Default)]
struct Playback {
    player: Option<Player>,
    media: Option<PlaybackRuntime>,
    timer: Timer,
    last_audible: u8,
}

impl Playback {
    fn apply(&mut self, ui: &QuickPreview, action: Action) -> Result<()> {
        let store = ui.global::<Store>();
        match (action, self.player.as_mut()) {
            (Action::Open, _) => self.open(ui),
            (_, None) => Ok(()),
            (Action::Refresh, Some(player)) => player.tick(ui),
            (Action::Toggle, Some(player)) => player.toggle(),
            (Action::Seek(ratio), Some(player)) => player.seek(ratio),
            (Action::Mute, Some(player)) => player.toggle_mute(&store, self.last_audible),
            (Action::Volume(level), Some(player)) => {
                let volume = level.clamp(0, 100) as u8;
                player.change_volume(&store, volume)?;
                if volume > 0 {
                    self.last_audible = volume;
                }
                Ok(())
            }
        }
    }

    fn clear(&mut self, ui: &QuickPreview) {
        self.timer.stop();
        if let Some(player) = self.player.take() {
            player.hide(ui);
        }
        let store = ui.global::<Store>();
        store.set_playback_ready(false);
        store.set_playing(false);
        store.set_playback_has_audio(false);
        store.set_play_position(0.);
        store.set_clip_duration(0.);
        store.set_time_label(Default::default());
    }

    fn open(&mut self, ui: &QuickPreview) -> Result<()> {
        self.clear(ui);
        let store = ui.global::<Store>();
        store.set_playback_error(Default::default());
        let volume = store.get_playback_volume() as u8;
        self.last_audible = if volume == 0 { 100 } else { volume };
        self.player = Some(Player::open(
            ui,
            Path::new(ui.get_clip_path().as_str()),
            &mut self.media,
            None,
            store.get_muted(),
            volume,
        )?);
        let weak = ui.as_weak();
        self.timer
            .start(TimerMode::Repeated, Duration::from_millis(100), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.invoke_refresh_player();
                }
            });
        Ok(())
    }
}

fn bind(ui: &QuickPreview) {
    let store = ui.global::<Store>();
    // Reuse the floating transport without changing the native window state.
    store.set_player_fullscreen(true);
    store.set_playback_rate(1.);
    store.on_playback_time(|seconds| crate::features::library::timestamp(seconds as u64));
    let weak = ui.as_weak();
    ui.on_dismiss(move || {
        if let Some(ui) = weak.upgrade() {
            let _ = ui.hide();
        }
    });

    let playback = Rc::new(RefCell::new(Playback::default()));
    let weak = ui.as_weak();
    let update = move |action| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut state) = playback.try_borrow_mut() else {
            return;
        };
        if let Err(error) = state.apply(&ui, action) {
            state.clear(&ui);
            ui.global::<Store>()
                .set_playback_error(format!("{error:#}").into());
        }
    };
    let open = update.clone();
    store.on_retry_playback(move || open(Action::Open));
    let tick = update.clone();
    ui.on_refresh_player(move || tick(Action::Refresh));
    let toggle = update.clone();
    ui.on_play_toggle(move || toggle(Action::Toggle));
    let seek = update.clone();
    ui.on_seek(move |ratio| seek(Action::Seek(ratio)));
    let volume = update.clone();
    ui.on_change_playback_volume(move |level| volume(Action::Volume(level)));
    ui.on_mute_toggle(move || update(Action::Mute));
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::platform::{Key, PointerEventButton, WindowEvent, update_timers_and_animations};
    use std::cell::Cell;

    #[test]
    fn preview_keys_and_floating_controls_without_a_dashboard() -> Result<()> {
        let now = Rc::new(Cell::new(0));
        let clock = now.clone();
        crate::test_platform(move || Duration::from_millis(clock.get()))?;
        let ui = QuickPreview::new()?;
        bind(&ui);
        let store = ui.global::<Store>();
        store.set_clip_duration(20.);
        store.set_play_position(0.5);
        store.set_playback_ready(true);
        store.set_playing(true);
        let toggles = Rc::new(Cell::new(0));
        let count = toggles.clone();
        ui.on_play_toggle(move || count.set(count.get() + 1));
        let seek = Rc::new(Cell::new(0.));
        let position = seek.clone();
        ui.on_seek(move |value| position.set(value));
        ui.window().set_size(slint::LogicalSize::new(320., 200.));
        ui.show()?;
        let controls = |ms| -> Result<bool> {
            now.set(ms);
            update_timers_and_animations();
            ui.window().take_snapshot()?;
            update_timers_and_animations();
            Ok(ui.get_video_overlay().width > 0.)
        };
        let press = |key: Key| {
            let text: slint::SharedString = key.into();
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        };
        assert!(controls(0)?);
        assert!(!controls(2600)?);
        store.on_retry_playback(|| {});
        activate(
            &ui,
            ClipPreview {
                path: "Clip-b.mp4".into(),
                theme: clipp_protocol::AppTheme::Oled,
                muted: true,
                volume: 25,
                activation_token: None,
            },
        );
        assert!(controls(2601)?);
        assert!(store.get_muted());
        assert_eq!(store.get_playback_volume(), 25);
        assert_eq!(
            ui.global::<Theme>().get_selected(),
            clipp_protocol::AppTheme::Oled as i32
        );
        assert!(!controls(5200)?);
        press(Key::LeftArrow);
        assert_eq!(seek.get(), 0.25);
        assert!(controls(5201)?);
        press(Key::RightArrow);
        assert_eq!(seek.get(), 0.75);
        press(Key::Space);
        assert_eq!(toggles.get(), 1);
        store.set_playing(false);
        // The middle of the seek bar must still be clickable at the minimum window width.
        let position = slint::LogicalPosition::new(208., 156.);
        let button = PointerEventButton::Left;
        ui.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        ui.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        assert!((0.4..0.6).contains(&seek.get()));
        ui.window().set_size(slint::LogicalSize::new(800., 450.));
        assert!(controls(5300)?);
        assert!(controls(8000)?);
        assert_eq!(ui.get_video_width(), 800.);
        assert_eq!(ui.get_video_height(), 450.);
        press(Key::Escape);
        assert!(!ui.window().is_visible());
        Ok(())
    }

    #[test]
    fn reads_one_complete_bounded_activation_at_a_time() {
        let mut input =
            &b"{\"path\":\"Clip-a.mp4\",\"theme\":\"oled\",\"muted\":true,\"volume\":25}\n{}"[..];
        let clip = next_clip(&mut input).unwrap();
        assert_eq!(clip.theme, clipp_protocol::AppTheme::Oled);
        assert!(clip.muted);
        assert_eq!(clip.volume, 25);
        assert!(next_clip(&mut input).is_err());
        let large = vec![b' '; clipp_protocol::MAX_FRAME + 1];
        let mut input = large.as_slice();
        assert!(next_clip(&mut input).is_err());
        assert_eq!(input.len(), 1);
    }
}
