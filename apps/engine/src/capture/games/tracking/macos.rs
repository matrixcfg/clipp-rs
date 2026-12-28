use super::{Detector, GameKey, PathBuf, Selector};
use crate::capture::macos::Window;

struct PresenceGame {
    owner: Window,
    path: PathBuf,
    key: GameKey,
}

#[derive(Default)]
pub(super) struct Desktop {
    sharing: Option<Selector>,
    foreground: Option<Window>,
    game: Option<PresenceGame>,
}

impl Detector {
    pub fn end_run(&mut self) {
        self.desktop = Desktop::default();
        self.reset_presence = true;
    }

    pub(super) fn sample_source(&mut self, selector: Selector) -> Option<PathBuf> {
        if let Selector::Display(display) = selector
            && self.desktop.sharing == Some(selector)
        {
            // Keep the owner and path from the same WindowServer snapshot.
            let sample = display.foreground();
            self.desktop.foreground = sample.as_ref().map(|(owner, _)| *owner);
            return sample.map(|(_, path)| path);
        }
        self.desktop = Desktop::default();
        selector.executable()
    }

    pub fn presence_key(&mut self, selector: Option<Selector>) -> Option<&GameKey> {
        self.presence_key_with(selector, Window::process_path)
    }

    fn presence_key_with(
        &mut self,
        selector: Option<Selector>,
        process_path: impl Fn(Window) -> Option<PathBuf>,
    ) -> Option<&GameKey> {
        let display = selector.filter(|s| matches!(s, Selector::Display(_)));
        if self.desktop.sharing != display {
            // Opting in or changing displays requires a fresh foreground sample.
            self.desktop = Desktop {
                sharing: display,
                ..Default::default()
            };
        }
        // Even a cached match for the same key must start a new timer after a stop.
        if std::mem::take(&mut self.reset_presence) {
            return None;
        }
        let (source, _, path) = self.sample.as_ref()?;
        if Some(*source) != selector {
            return None;
        }
        if display.is_none() {
            return self.game(path.as_deref()).map(|g| &g.key);
        }

        // Check the previous launch first. A replacement can already be in
        // the foreground by the time we notice the original process exited.
        if let Some(active) = &self.desktop.game
            && process_path(active.owner).as_ref() != Some(&active.path)
        {
            self.desktop.game = None;
            return None;
        }
        if let (Some(owner), Some(path)) = (self.desktop.foreground, path)
            && let Some(game) = self.game(Some(path))
        {
            // Metadata can arrive after this candidate exited. Only a verified
            // replacement may displace the still-running game.
            let current = self.desktop.game.as_ref().is_some_and(|active| {
                active.owner == owner && active.path == *path && active.key == game.key
            });
            if !current && process_path(owner).as_ref() == Some(path) {
                self.desktop.game = Some(PresenceGame {
                    owner,
                    path: path.clone(),
                    key: game.key.clone(),
                });
            }
            self.desktop.foreground = None;
        }
        self.desktop.game.as_ref().map(|g| &g.key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::games::tracking::Game;
    use std::{path::Path, time::Instant};

    const PILOT: &str = "/Games/Flight.app/Contents/MacOS/Pilot";
    const RACER: &str = "/Games/Racer.app/Contents/MacOS/Racer";

    fn display() -> Selector {
        Selector::Display(Default::default())
    }

    fn sample(d: &mut Detector, owner: Window, path: &str) -> GameKey {
        let key = GameKey {
            executable: path.rsplit('/').next().unwrap().to_ascii_lowercase(),
            store: None,
        };
        d.cache.push_back((
            path.into(),
            Instant::now(),
            Some(Game {
                name: "Private label".into(),
                key: key.clone(),
                icon: None,
            }),
        ));
        d.sample = Some((display(), Instant::now(), Some(path.into())));
        d.desktop.foreground = Some(owner);
        key
    }

    fn presence<'a>(d: &'a mut Detector, live: &[(Window, &str)]) -> Option<&'a GameKey> {
        d.presence_key_with(Some(display()), |owner| {
            live.iter()
                .find(|(window, _)| *window == owner)
                .map(|(_, path)| PathBuf::from(path))
        })
    }

    fn playing() -> (Detector, Window, GameKey) {
        let mut d = Detector::new(PathBuf::new());
        assert!(presence(&mut d, &[]).is_none());
        let owner = Window::fixture(8, 11);
        let key = sample(&mut d, owner, PILOT);
        assert_eq!(presence(&mut d, &[(owner, PILOT)]), Some(&key));
        (d, owner, key)
    }

    #[test]
    fn only_presence_follows_the_running_game_after_focus_loss() {
        let (mut d, owner, key) = playing();
        let browser = Path::new("/Apps/Browser");
        d.sample = Some((display(), Instant::now(), Some(browser.into())));
        d.desktop.foreground = Some(Window::fixture(9, 22));
        assert_eq!(presence(&mut d, &[(owner, PILOT)]), Some(&key));
        assert!(d.game(Some(browser)).is_none());
        d.sample = Some((display(), Instant::now(), None));
        d.desktop.foreground = None;
        assert_eq!(presence(&mut d, &[(owner, PILOT)]), Some(&key));
        assert!(presence(&mut d, &[]).is_none());
    }

    #[test]
    fn an_exited_candidate_cannot_displace_a_verified_game() {
        let (mut d, owner, key) = playing();
        let other = Window::fixture(9, 22);
        let next = sample(&mut d, other, RACER);
        let pending = d.cache.pop_back().unwrap();
        assert_eq!(
            presence(&mut d, &[(owner, PILOT), (other, RACER)]),
            Some(&key)
        );
        d.cache.push_back(pending);
        assert_eq!(presence(&mut d, &[(owner, PILOT)]), Some(&key));
        assert_eq!(presence(&mut d, &[(owner, PILOT)]), Some(&key));
        let replacement = Window::fixture(9, 33);
        sample(&mut d, replacement, RACER);
        assert_eq!(
            presence(&mut d, &[(owner, PILOT), (replacement, RACER)]),
            Some(&next)
        );
    }

    #[test]
    fn pid_reuse_breaks_the_timer_even_for_the_same_executable() {
        let (mut d, _, key) = playing();
        let relaunched = Window::fixture(8, 12);
        sample(&mut d, relaunched, PILOT);
        assert!(presence(&mut d, &[(relaunched, PILOT)]).is_none());
        assert_eq!(presence(&mut d, &[(relaunched, PILOT)]), Some(&key));
        assert!(presence(&mut d, &[(relaunched, RACER)]).is_none());
    }

    #[test]
    fn sharing_changes_and_invalidation_require_a_fresh_sample() {
        for target in [None, Some(Selector::Window(Window::fixture(1, 2)))] {
            let (mut d, owner, key) = playing();
            assert!(d.presence_key(target).is_none());
            assert!(presence(&mut d, &[(owner, PILOT)]).is_none());
            sample(&mut d, owner, PILOT);
            assert_eq!(presence(&mut d, &[(owner, PILOT)]), Some(&key));
            d.invalidate();
            assert!(presence(&mut d, &[(owner, PILOT)]).is_none());
        }
    }

    #[test]
    fn an_immediate_restart_on_a_cached_window_resets_game_time() {
        let (mut d, owner, key) = playing();
        d.end_run();
        let window = Selector::Window(owner);
        d.sample = Some((window, Instant::now(), Some(PILOT.into())));
        assert!(d.presence_key(Some(window)).is_none());
        assert_eq!(d.presence_key(Some(window)), Some(&key));
    }
}
