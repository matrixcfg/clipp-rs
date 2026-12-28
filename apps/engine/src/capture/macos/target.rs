//! CoreGraphics supplies identities, never pixels. ScreenCaptureKit opens
//! only the exact display or window resolved here.
use crate::capture::games;
use anyhow::{Context, Result, ensure};
use clipp_protocol::{AUTO_GAME, Choice, Settings};
use std::{
    collections::{HashMap, HashSet},
    ffi::{CStr, c_char, c_void},
    hash::{BuildHasher, RandomState},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

type Visitor = extern "C" fn(*mut c_void, u32, i32, u64, *const c_char, *const c_char);
unsafe extern "C" {
    fn clipp_screen_access() -> bool;
    fn clipp_request_screen_access() -> bool;
    fn clipp_displays(items: *mut Display, capacity: usize) -> usize;
    fn clipp_display_matches(id: u32, uuid: *const u8) -> bool;
    fn clipp_windows(context: *mut c_void, visit: Visitor, display: u32) -> bool;
    fn clipp_window_matches(id: u32, pid: i32, launch: u64) -> bool;
    fn clipp_game_window_gone(id: u32, pid: i32, launch: u64) -> bool;
    fn clipp_process_path(pid: i32, launch: u64, output: *mut c_char, capacity: u32) -> bool;
}

#[repr(C)]
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Display {
    id: u32,
    uuid: [u8; 16],
    width: u32,
    height: u32,
}

impl Display {
    pub(in crate::capture) fn foreground(self) -> Option<(Window, PathBuf)> {
        let row = windows(self.id).ok()?.into_iter().next()?;
        Some((row.window, row.path))
    }

    fn target(self) -> String {
        format!("display:mac:{:032x}", u128::from_be_bytes(self.uuid))
    }

    fn find(target: &str, list: &[Display]) -> Result<Self> {
        let mut matches = list.iter().filter(|d| d.target() == target);
        let display = *matches
            .next()
            .context("Selected display disconnected. Choose a display again")?;
        ensure!(
            matches.next().is_none(),
            "Ambiguous display identity. Choose another source"
        );
        Ok(display)
    }
}

fn displays() -> Vec<Display> {
    let mut list = [Display::default(); 32];
    // The bridge fills at most capacity entries, primary display first.
    let count = unsafe { clipp_displays(list.as_mut_ptr(), list.len()) };
    list[..count].to_vec()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Window {
    id: u32,
    pid: i32,
    launch: u64,
}

impl Window {
    // The owner can still be running with no visible windows.
    pub(in crate::capture) fn process_path(self) -> Option<PathBuf> {
        let mut path = [0; 4096];
        if !unsafe {
            clipp_process_path(self.pid, self.launch, path.as_mut_ptr(), path.len() as u32)
        } {
            return None;
        }
        Some(
            unsafe { CStr::from_ptr(path.as_ptr()) }
                .to_str()
                .ok()?
                .into(),
        )
    }

    #[cfg(test)]
    pub(in crate::capture) fn fixture(pid: i32, launch: u64) -> Self {
        Self { id: 1, pid, launch }
    }
}

struct Candidate {
    window: Window,
    path: PathBuf,
    label: String,
}

extern "C" fn visit(
    context: *mut c_void,
    id: u32,
    pid: i32,
    launch: u64,
    path: *const c_char,
    title: *const c_char,
) {
    // The callback is synchronous. The path and label only live for this call.
    let rows = unsafe { &mut *context.cast::<Vec<Candidate>>() };
    let Ok(path) = unsafe { CStr::from_ptr(path) }.to_str() else {
        return;
    };
    if rows.len() == 256 || !Path::new(path).is_absolute() || path.ends_with("/clipp-dashboard") {
        return;
    }
    let label = unsafe { CStr::from_ptr(title) }
        .to_string_lossy()
        .chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect();
    rows.push(Candidate {
        window: Window { id, pid, launch },
        path: path.into(),
        label,
    });
}

fn windows(display: u32) -> Result<Vec<Candidate>> {
    let mut rows = Vec::new();
    ensure!(
        unsafe { clipp_windows(std::ptr::from_mut(&mut rows).cast(), visit, display) },
        "Cannot list windows. Allow Screen & System Audio Recording in System Settings"
    );
    Ok(rows)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Selector {
    #[cfg(test)]
    Fixture,
    Display(Display),
    Window(Window),
}

impl Selector {
    pub(crate) fn request_access() -> Result<()> {
        ensure!(
            unsafe { clipp_request_screen_access() },
            "Allow clipp-rs under Privacy & Security → Screen & System Audio Recording, then quit the recorder and reopen it"
        );
        Ok(())
    }

    pub(crate) fn restore_display(settings: &mut Settings) -> Option<&'static str> {
        if settings.target.starts_with("display:") {
            let list = displays();
            if settings.target == "display:0" {
                // Initial picker default only. Never restore an armed source by index.
                if let Some(first) = list.first() {
                    settings.target = first.target();
                }
                return settings
                    .replay_enabled
                    .then_some("Check the selected display before turning Replay on");
            }
            if settings.replay_enabled && Display::find(&settings.target, &list).is_err() {
                return Some("The saved display is unavailable. Select a display to resume Replay");
            }
        }
        (settings.replay_enabled && !unsafe { clipp_screen_access() }).then_some(
            "Replay paused. Allow Screen & System Audio Recording and enable Replay again",
        )
    }

    pub(in crate::capture) fn resolve(target: &str, selected: Option<&Binding>) -> Result<Self> {
        #[cfg(test)]
        if target == "display:mac:00000000000000000000000000000000"
            && clipp_protocol::scope()?.starts_with("recording-test-")
        {
            return Ok(Self::Fixture);
        }
        if target.starts_with("display:") {
            return Ok(Self::Display(Display::find(target, &displays())?));
        }
        let binding = selected.context("Waiting for a recognized game or selected window")?;
        ensure!(
            if binding.ticket == 0 {
                target == AUTO_GAME
            } else {
                target == format!("window:{}", binding.ticket)
            },
            "Select the window again"
        );
        let selector = Self::Window(binding.window);
        selector.check()?;
        Ok(selector)
    }

    // Only GameFinder issues ticket zero. Its recognition is available
    // before the asynchronous title and artwork lookup finishes.
    pub(super) fn confirmed_game<'a>(
        self,
        binding: Option<&'a Binding>,
        current: Option<&Path>,
    ) -> Result<&'a Path> {
        binding
            .filter(|b| b.ticket == 0 && self == Self::Window(b.window))
            .and_then(|b| b.executable.as_deref())
            .filter(|path| Some(*path) == current)
            .context("The selected game changed before capture started")
    }

    pub(super) fn native(self) -> (u32, i32) {
        match self {
            #[cfg(test)]
            Self::Fixture => (0, 0),
            Self::Display(d) => (d.id, 0),
            Self::Window(w) => (w.id, w.pid),
        }
    }

    // The first display capture can request consent after validating the
    // source. Once sharing starts, permission loss must end the run even
    // if ScreenCaptureKit has not delivered its stop callback yet.
    pub(super) fn before_capture(self) -> Result<()> {
        match self {
            #[cfg(test)]
            Self::Fixture => {}
            Self::Window(w) => ensure!(
                unsafe { clipp_window_matches(w.id, w.pid, w.launch) },
                "The selected window closed or sharing stopped. Choose a window again"
            ),
            Self::Display(d) => ensure!(
                unsafe { clipp_display_matches(d.id, d.uuid.as_ptr()) },
                "The selected display disconnected. Choose a display again"
            ),
        }
        Ok(())
    }

    pub(crate) fn check(self) -> Result<()> {
        self.before_capture()?;
        if matches!(self, Self::Display(_)) {
            ensure!(
                unsafe { clipp_screen_access() },
                "Display sharing stopped. Check Screen & System Audio Recording in System Settings"
            );
        }
        Ok(())
    }

    pub(crate) fn executable(self) -> Option<PathBuf> {
        match self {
            #[cfg(test)]
            Self::Fixture => None,
            Self::Display(d) => d.foreground().map(|(_, path)| path),
            Self::Window(w) => w.process_path(),
        }
    }
}

pub(crate) struct Binding {
    ticket: u64,
    window: Window,
    pub(crate) executable: Option<PathBuf>,
}

impl Binding {
    pub(super) fn game_ended(&self) -> bool {
        let w = self.window;
        self.ticket == 0 && unsafe { clipp_game_window_gone(w.id, w.pid, w.launch) }
    }

    pub fn alive(&self) -> bool {
        Selector::Window(self.window).check().is_ok()
    }

    pub fn prepare(
        target: &mut String,
        previous: Option<&Arc<Self>>,
        offers: &WindowOffers,
    ) -> Result<Option<Arc<Self>>> {
        if target == "display:0" {
            *target = displays().first().context("No active display")?.target();
        }
        let Some(id) = target.strip_prefix("window:") else {
            return Ok(None);
        };
        let ticket = id.parse::<u64>()?;
        if ticket == 0 {
            return Ok(None);
        }
        if let Some(prior) = previous.filter(|w| w.ticket == ticket) {
            return Ok(Some(Arc::clone(prior)));
        }
        let selected = offers
            .0
            .lock()
            .unwrap()
            .get(&ticket)
            .cloned()
            .context("Refresh the window list")?;
        ensure!(
            selected.alive(),
            "Selected window closed. Refresh the window list"
        );
        Ok(Some(selected))
    }
}

#[derive(Default)]
pub(crate) struct WindowOffers(Mutex<HashMap<u64, Arc<Binding>>>);

impl WindowOffers {
    fn refresh(&self, rows: &[Candidate]) -> Vec<Arc<Binding>> {
        let mut offers = self.0.lock().unwrap();
        let mut next = HashMap::new();
        // Keep a ticket only while continuously offered. Hash with a fresh
        // seed so a previous process's ticket cannot address a new window.
        let seed = RandomState::new();
        let mut result = Vec::new();
        for row in rows {
            let prior = offers.values().find(|b| b.window == row.window);
            let binding = prior.cloned().unwrap_or_else(|| {
                let mut ticket = seed.hash_one(row.window).max(1);
                while next.contains_key(&ticket) || offers.contains_key(&ticket) {
                    ticket = ticket.wrapping_add(1).max(1);
                }
                Arc::new(Binding {
                    ticket,
                    window: row.window,
                    executable: Some(row.path.clone()),
                })
            });
            next.insert(binding.ticket, binding.clone());
            result.push(binding);
        }
        *offers = next;
        result
    }
}

pub(super) fn targets(
    offers: &WindowOffers,
    root: &Path,
    settings: &Settings,
) -> Result<Vec<Choice>> {
    let mut targets: Vec<_> = displays()
        .into_iter()
        .enumerate()
        .map(|(i, d)| Choice {
            id: d.target(),
            label: format!("Display {} · {} × {}", i + 1, d.width, d.height),
        })
        .collect();
    targets.push(Choice {
        id: AUTO_GAME.into(),
        label: "Automatically detect a game".into(),
    });
    let rows = if unsafe { clipp_screen_access() } {
        windows(0)?
    } else {
        Vec::new()
    };
    let mut titles = HashMap::new();
    for (binding, row) in offers.refresh(&rows).into_iter().zip(&rows) {
        let game = titles.entry(&row.path).or_insert_with(|| {
            settings
                .preset_for(Some(&row.path))
                .map(|p| p.name.clone())
                .or_else(|| games::recognize(root, &row.path))
        });
        targets.push(Choice {
            id: format!("window:{}", binding.ticket),
            label: match game {
                Some(name) if row.label != *name => format!("Game · {name} — {}", row.label),
                Some(name) => format!("Game · {name}"),
                None => row.label.clone(),
            },
        });
    }
    Ok(targets)
}

#[derive(Default)]
pub(crate) struct GameFinder {
    non_games: HashSet<Window>,
    next: Option<Instant>,
}

impl GameFinder {
    pub(crate) fn available() -> bool {
        true
    }

    pub fn find(
        &mut self,
        _offers: &WindowOffers,
        root: &Path,
        settings: &Settings,
    ) -> Result<Option<Arc<Binding>>> {
        let now = Instant::now();
        if self.next.is_some_and(|t| now < t) {
            return Ok(None);
        }
        self.next = Some(now + Duration::from_secs(2));
        let rows = windows(0)?;
        let visible: HashSet<_> = rows.iter().map(|row| row.window).collect();
        self.non_games.retain(|w| visible.contains(w));
        for row in rows {
            if let Some(binding) = self.candidate(root, settings, row)
                && binding.alive()
            {
                return Ok(Some(Arc::new(binding)));
            }
        }
        Ok(None)
    }

    fn candidate(&mut self, root: &Path, settings: &Settings, row: Candidate) -> Option<Binding> {
        // Only cache negative matches. A transient failure of the final
        // liveness check must not hide a game until its window is recreated.
        if self.non_games.contains(&row.window) {
            return None;
        }
        if !games::automatic_candidate(root, settings, &row.path) {
            self.non_games.insert(row.window);
            return None;
        }
        Some(Binding {
            ticket: 0,
            window: row.window,
            executable: Some(row.path),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_replay_requires_proof_the_game_window_is_gone() {
        unsafe extern "C" {
            fn clipp_game_window_fixture() -> bool;
        }
        // SAFETY: synthetic WindowServer snapshots and process stamps only.
        assert!(unsafe { clipp_game_window_fixture() });
    }

    #[test]
    fn a_valid_display_still_needs_permission_to_continue_sharing() {
        let Some(display) = displays().first().copied() else {
            return;
        };
        let selector = Selector::Display(display);
        selector.before_capture().unwrap();
        // Preflight only. The test must never open the system permission dialog.
        assert_eq!(selector.check().is_ok(), unsafe { clipp_screen_access() });
        let mut stale = display;
        stale.uuid[0] ^= 1;
        assert!(Selector::Display(stale).before_capture().is_err());
    }

    #[test]
    fn reordering_or_reusing_display_ids_never_redirects_capture() {
        let a = Display {
            id: 1,
            uuid: [10; 16],
            ..Default::default()
        };
        let b = Display {
            id: 2,
            uuid: [11; 16],
            ..Default::default()
        };
        let moved = Display { id: 3, ..a };
        assert_eq!(Display::find(&a.target(), &[b, moved]).unwrap(), moved);
        assert!(Display::find(&a.target(), &[Display { id: 1, ..b }]).is_err());
        assert!(Display::find(&a.target(), &[a, moved]).is_err());
        assert!(Display::find("display:0", &[a]).is_err());
    }

    #[test]
    fn a_recognized_game_can_be_reconsidered_after_a_failed_bind() {
        let root = tempfile::tempdir().unwrap();
        let row = || Candidate {
            window: Window {
                id: 7,
                pid: 3,
                launch: 11,
            },
            path: root.path().join("Flight.app/Contents/MacOS/Pilot"),
            label: "Flight".into(),
        };
        let mut settings = Settings::default();
        settings.game_presets.push(clipp_protocol::GamePreset {
            executable: row().path,
            ..Default::default()
        });
        let mut finder = GameFinder::default();
        for _ in 0..2 {
            assert!(finder.candidate(root.path(), &settings, row()).is_some());
        }
        settings.game_presets[0].mode = clipp_protocol::GameMode::Off;
        assert!(finder.candidate(root.path(), &settings, row()).is_none());
        assert!(finder.non_games.contains(&row().window));
    }

    #[test]
    fn game_audio_starts_only_for_the_exact_automatic_window_and_executable() {
        let window = Window {
            id: 8,
            pid: 3,
            launch: 42,
        };
        let game = Path::new("/Games/Pilot");
        let mut binding = Binding {
            ticket: 0,
            window,
            executable: Some(game.to_owned()),
        };
        let selector = Selector::Window(window);
        assert_eq!(
            selector.confirmed_game(Some(&binding), Some(game)).unwrap(),
            game
        );
        assert!(selector.confirmed_game(Some(&binding), None).is_err());
        assert!(
            selector
                .confirmed_game(Some(&binding), Some(Path::new("/Games/Other")))
                .is_err()
        );
        assert_eq!(
            Selector::resolve("window:0", Some(&binding))
                .unwrap_err()
                .to_string(),
            "Select the window again"
        );
        binding.window.launch += 1;
        assert!(selector.confirmed_game(Some(&binding), Some(game)).is_err());
        binding.window = window;
        binding.ticket = 987;
        assert!(selector.confirmed_game(Some(&binding), Some(game)).is_err());
        assert_eq!(
            Selector::resolve(AUTO_GAME, Some(&binding))
                .unwrap_err()
                .to_string(),
            "Select the window again"
        );
        assert!(!binding.game_ended());
    }

    #[test]
    fn tickets_expire_after_disappearance_or_a_change_of_owner() {
        let offers = WindowOffers::default();
        let mut row = Candidate {
            window: Window {
                id: 3,
                pid: 7,
                launch: 11,
            },
            path: "/app".into(),
            label: String::new(),
        };
        let ticket = |row: &Candidate| offers.refresh(std::slice::from_ref(row))[0].ticket;
        let first = ticket(&row);
        assert_ne!(first, 0);
        assert_eq!(first, ticket(&row));
        row.window.launch += 1;
        let second = ticket(&row);
        assert_ne!(first, second);
        row.window.pid += 1;
        let third = ticket(&row);
        assert_ne!(second, third);
        offers.refresh(&[]);
        assert!(matches!(
            Binding::prepare(&mut format!("window:{third}"), None, &offers),
            Err(error) if error.to_string() == "Refresh the window list"
        ));
        assert_ne!(third, ticket(&row));
        assert!(Selector::resolve("window:0", None).is_err());
        assert!(Selector::resolve(AUTO_GAME, None).is_err());
    }
}
