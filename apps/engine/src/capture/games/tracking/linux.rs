use super::{Detector, Game, GameKey, PathBuf, Selector};
use crate::capture::linux::x11::WindowProcess;

struct PresenceGame {
    process: WindowProcess,
    path: PathBuf,
    key: GameKey,
}

#[derive(Default)]
pub(super) struct Desktop {
    sharing: Option<Selector>,
    foreground: Option<WindowProcess>,
    game: Option<PresenceGame>,
}

impl Detector {
    pub(super) fn sample_source(&mut self, selector: Selector) -> Option<PathBuf> {
        if self.desktop.sharing != Some(selector) {
            self.desktop = Desktop::default();
            return selector.executable();
        }
        self.desktop.foreground = selector.process();
        self.desktop.foreground.as_ref()?.executable()
    }

    pub fn presence_key(&mut self, selector: Option<Selector>) -> Option<&GameKey> {
        let display = selector.filter(|s| matches!(s, Selector::Display(_)));
        if self.desktop.sharing != display {
            // Wait for a fresh sample after opt-in, a restart or a display change.
            self.desktop = Desktop {
                sharing: display,
                ..Default::default()
            };
        }
        let (source, _, path) = self.sample.as_ref()?;
        if Some(*source) != selector {
            return None;
        }
        if display.is_none() {
            return self.game(path.as_deref()).map(|g| &g.key);
        }

        // Check the previous instance before accepting a new sample. An exit
        // must reset the timer even if the same game has already relaunched.
        if let Some(game) = &self.desktop.game
            && game.process.executable().as_ref() != Some(&game.path)
        {
            self.desktop.game = None;
            return None;
        }
        if let (Some(process), Some(path)) = (&self.desktop.foreground, path)
            && let Some(game) = self.game(Some(path))
        {
            // Metadata lookup is asynchronous. Never publish a stale result.
            if process.executable().as_ref() != Some(path) {
                self.desktop.foreground = None;
                self.desktop.game = None;
                return None;
            }
            let key = game.key.clone();
            self.desktop.game = Some(PresenceGame {
                process: self.desktop.foreground.take()?,
                path: path.clone(),
                key,
            });
        }
        self.desktop.game.as_ref().map(|g| &g.key)
    }

    pub fn status_game(&mut self, selector: Option<Selector>) -> Option<(PathBuf, Game)> {
        let exe = self.sample(selector?)?;
        let game = self.game(Some(&exe))?.clone();
        Some((exe, game))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::linux::x11::{Monitor, Ticket};
    use std::{
        env,
        io::Read,
        process::{self, Command, Stdio},
        time::Instant,
    };

    fn display(output: u32) -> Selector {
        Selector::Display(Monitor {
            output,
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        })
    }

    fn sample_game(d: &mut Detector, pid: u32, name: &str) -> GameKey {
        let exe = env::current_exe().unwrap();
        let key = GameKey {
            executable: name.into(),
            store: None,
        };
        d.cache.clear();
        d.cache.push_back((
            exe.clone(),
            Instant::now(),
            Some(Game {
                name: name.into(),
                key: key.clone(),
                icon: None,
            }),
        ));
        d.sample = Some((display(1), Instant::now(), Some(exe)));
        d.desktop.foreground = Some(WindowProcess::open(pid).unwrap());
        key
    }

    #[test]
    fn display_presence_survives_focus_loss_but_not_process_exit() {
        const CHILD: &str = "CLIPP_TEST_X11_GAME";
        if env::var_os(CHILD).is_some() {
            let _ = std::io::stdin().read(&mut [0]);
            return;
        }
        let mut child = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "capture::games::tracking::linux::tests::display_presence_survives_focus_loss_but_not_process_exit",
            ])
            .env(CHILD, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut d = Detector::new(PathBuf::new());
        let target = Some(display(1));
        assert!(d.presence_key(target).is_none());
        let key = sample_game(&mut d, child.id(), "pilot");
        assert_eq!(d.presence_key(target), Some(&key));
        let other = PathBuf::from("/apps/browser");
        d.sample = Some((display(1), Instant::now(), Some(other.clone())));
        d.desktop.foreground = WindowProcess::open(process::id());
        assert_eq!(d.presence_key(target), Some(&key));
        assert!(d.game(Some(&other)).is_none());
        d.sample = Some((display(1), Instant::now(), None));
        d.desktop.foreground = None;
        assert_eq!(d.presence_key(target), Some(&key));
        assert!(child.wait().unwrap().success());
        // A replacement running the same executable must get a new timer.
        sample_game(&mut d, process::id(), "pilot");
        assert!(d.presence_key(target).is_none());
        assert_eq!(d.presence_key(target), Some(&key));
    }

    #[test]
    fn display_presence_requires_fresh_evidence_after_sharing_or_source_changes() {
        let target = Some(display(1));
        for next in [
            None,
            Some(display(2)),
            Some(Selector::PortalMonitor),
            Some(Selector::Window(Ticket { xid: 5, id: 8 })),
        ] {
            let mut d = Detector::new(PathBuf::new());
            assert!(d.presence_key(target).is_none());
            let key = sample_game(&mut d, process::id(), "pilot");
            assert_eq!(d.presence_key(target), Some(&key));
            assert!(d.presence_key(next).is_none());
            assert!(d.presence_key(target).is_none());
            sample_game(&mut d, process::id(), "pilot");
            assert_eq!(d.presence_key(target), Some(&key));
        }
    }

    #[test]
    fn delayed_recognition_cannot_publish_an_unverified_executable() {
        let mut d = Detector::new(PathBuf::new());
        let target = Some(display(1));
        assert!(d.presence_key(target).is_none());
        sample_game(&mut d, process::id(), "pilot");
        let stale = PathBuf::from("/games/old");
        d.cache[0].0 = stale.clone();
        d.sample = Some((display(1), Instant::now(), Some(stale)));
        assert!(d.presence_key(target).is_none());
        assert!(d.presence_key(target).is_none());
    }

    #[test]
    fn a_new_recognized_game_takes_over_until_detection_is_invalidated() {
        let mut d = Detector::new(PathBuf::new());
        let target = Some(display(1));
        assert!(d.presence_key(target).is_none());
        let key = sample_game(&mut d, process::id(), "pilot");
        assert_eq!(d.presence_key(target), Some(&key));
        let next = sample_game(&mut d, process::id(), "racer");
        assert_eq!(d.presence_key(target), Some(&next));
        d.invalidate();
        assert!(d.presence_key(target).is_none());
    }
}
