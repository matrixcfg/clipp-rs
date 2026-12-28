//! Decide when replay needs an explicit restart.
use crate::storage::settings::store_settings;
use anyhow::Result;
use clipp_protocol::Settings;
use std::path::Path;

pub(super) fn restart_failed(
    root: &Path,
    settings: &mut Settings,
    error: anyhow::Error,
) -> anyhow::Error {
    // Reopening the old source would request another grant, or silently
    // restore a remembered display after the user cancelled the picker.
    if !settings.replay_enabled || !crate::capture::replay_policy().requires_grant {
        return error;
    }
    match pause_after_interruption(root, settings, None) {
        Ok(()) => error.context("Replay paused"),
        Err(save) => error.context(format!(
            "Replay paused, but could not save the change: {save:#}"
        )),
    }
}

pub(super) fn pause_after_interruption(
    root: &Path,
    settings: &mut Settings,
    selection: Option<&crate::capture::Binding>,
) -> Result<()> {
    if settings.replay_enabled
        && (settings.target != clipp_protocol::AUTO_GAME
            || !crate::capture::can_resume_auto_game(selection))
    {
        settings.replay_enabled = false;
        store_settings(root, settings)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::settings::load_settings;

    #[test]
    fn interrupted_replay_requires_an_explicit_restart() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut settings = Settings {
            target: "display:0".into(),
            replay_enabled: true,
            ..Default::default()
        };
        pause_after_interruption(root.path(), &mut settings, None)?;
        assert!(!settings.replay_enabled);
        assert_eq!(load_settings(root.path())?, settings);

        settings.replay_enabled = true;
        let missing = root.path().join("missing");
        assert!(pause_after_interruption(&missing, &mut settings, None).is_err());
        assert!(!settings.replay_enabled);
        Ok(())
    }

    #[test]
    fn interrupted_automatic_replay_without_a_binding() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut settings = Settings {
            target: clipp_protocol::AUTO_GAME.into(),
            replay_enabled: true,
            ..Default::default()
        };
        pause_after_interruption(root.path(), &mut settings, None)?;
        let policy = crate::capture::replay_policy();
        if policy.pause_on_source_loss && !policy.requires_grant {
            assert!(!settings.replay_enabled);
            assert_eq!(load_settings(root.path())?, settings);
        } else {
            assert!(settings.replay_enabled);
            assert!(!root.path().join("settings.json").exists());
        }
        Ok(())
    }
}
