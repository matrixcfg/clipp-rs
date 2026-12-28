use super::{Detector, Game, PathBuf, Selector};

impl Detector {
    #[cfg(target_os = "linux")]
    pub(super) fn sample_source(&self, selector: Selector) -> Option<PathBuf> {
        selector.executable()
    }

    #[cfg(target_os = "linux")]
    pub fn presence_key(&self, selector: Option<Selector>) -> Option<&super::GameKey> {
        let (source, _, exe) = self.sample.as_ref()?;
        (*source == selector?)
            .then(|| self.game(exe.as_deref()))
            .flatten()
            .map(|g| &g.key)
    }

    pub fn status_game(&mut self, selector: Option<Selector>) -> Option<(PathBuf, Game)> {
        let exe = self.sample(selector?)?;
        let game = self.game(Some(&exe))?.clone();
        Some((exe, game))
    }
}
