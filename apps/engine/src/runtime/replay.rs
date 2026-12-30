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
    // A failed change to application audio or a game preset must not
    // silently reopen the previous microphone or app, even in Auto mode.
    match pause(root, settings) {
        Ok(()) => error.context("Replay paused"),
        Err(save) => error.context(format!(
            "Replay paused, but could not save the change: {save:#}"
        )),
    }
}

fn pause(root: &Path, settings: &mut Settings) -> Result<()> {
    settings.replay_enabled = false;
    store_settings(root, settings)
}

pub(super) fn pause_after_interruption(
    root: &Path,
    settings: &mut Settings,
    selection: Option<&crate::capture::Binding>,
) -> Result<()> {
    interrupted(
        root,
        settings,
        crate::capture::can_resume_auto_game(selection),
    )
}

fn interrupted(root: &Path, settings: &mut Settings, game_ended: bool) -> Result<()> {
    if settings.replay_enabled && !(settings.target == clipp_protocol::AUTO_GAME && game_ended) {
        pause(root, settings)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::settings::load_settings;

    #[cfg(target_os = "macos")]
    #[test]
    fn a_failed_auto_capture_change_cannot_restore_the_previous_input() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut settings = Settings {
            target: clipp_protocol::AUTO_GAME.into(),
            replay_enabled: true,
            microphone: "prior microphone".into(),
            ..Default::default()
        };
        store_settings(root.path(), &settings)?;
        let error = restart_failed(
            root.path(),
            &mut settings,
            anyhow::anyhow!("Permission denied"),
        );
        assert!(format!("{error:#}").contains("Replay paused"));
        assert!(!settings.replay_enabled);
        assert_eq!(load_settings(root.path())?, settings);
        Ok(())
    }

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
        if cfg!(target_os = "macos") || (policy.pause_on_source_loss && !policy.requires_grant) {
            assert!(!settings.replay_enabled);
            assert_eq!(load_settings(root.path())?, settings);
        } else {
            assert!(settings.replay_enabled);
            assert!(!root.path().join("settings.json").exists());
        }
        Ok(())
    }

    #[test]
    fn automatic_game_detection_stays_armed_between_windows() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut settings = Settings {
            target: clipp_protocol::AUTO_GAME.into(),
            replay_enabled: true,
            ..Default::default()
        };
        interrupted(root.path(), &mut settings, true)?;
        assert!(settings.replay_enabled);
        assert!(!root.path().join("settings.json").exists());
        interrupted(root.path(), &mut settings, false)?;
        assert!(!settings.replay_enabled);
        assert_eq!(load_settings(root.path())?, settings);
        Ok(())
    }
}
