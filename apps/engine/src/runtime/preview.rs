use super::{Event, Library, Settings};
use anyhow::{Context, Result};
use clipp_protocol::{AppTheme, ClipPreview, installation::dashboard_command};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Stdio},
    sync::{Arc, Mutex, mpsc::SyncSender},
    thread,
};

// Only the controller owns the pipe between presses. Dropping it closes the
// preview on recorder shutdown, even if the recorder exits unexpectedly.
#[derive(Clone, Default)]
pub(super) struct Launcher {
    window: Arc<Mutex<Option<(u32, ChildStdin)>>>,
}

impl Launcher {
    pub(super) fn open(
        &self,
        root: &Path,
        settings: &Settings,
        activation_token: Option<String>,
        events: SyncSender<Event>,
    ) -> Result<()> {
        let launcher = self.clone();
        let root = root.to_owned();
        let theme = settings.theme.unwrap_or_default();
        let muted = settings.start_clips_muted.unwrap_or(false);
        let volume = settings.playback_volume.unwrap_or(100);
        // Keep disk access, process startup and pipe writes off the recording thread.
        thread::Builder::new()
            .name("clip preview".into())
            .spawn(move || {
                match launcher.activate(root, theme, muted, volume, activation_token) {
                    Ok(Some(mut child)) => {
                        let owner = Arc::downgrade(&launcher.window);
                        drop(launcher);
                        let result = child.wait();
                        if let Some(window) = owner.upgrade()
                            && let Ok(mut current) = window.lock()
                        {
                            current.take_if(|(pid, _)| *pid == child.id());
                        }
                        if !result.is_ok_and(|status| status.success()) {
                            let _ = events.try_send(Event::Notice(
                                "Preview error: The player stopped unexpectedly.".into(),
                            ));
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let _ = events.try_send(Event::Notice(format!("Preview error: {error:#}")));
                    }
                }
            })?;
        Ok(())
    }

    fn activate(
        &self,
        root: PathBuf,
        theme: AppTheme,
        muted: bool,
        volume: u8,
        activation_token: Option<String>,
    ) -> Result<Option<Child>> {
        // Coalesce presses while the previous activation is still in flight.
        let Ok(mut current) = self.window.try_lock() else {
            return Ok(None);
        };
        let path = Library::open_catalog(root)
            .and_then(|library| library.latest_clip())
            .map_err(anyhow::Error::msg)?
            .context("No saved clips are available yet.")?;
        let mut message = serde_json::to_vec(&ClipPreview {
            path,
            theme,
            muted,
            volume,
            activation_token,
        })?;
        message.push(b'\n');
        if let Some((_, pipe)) = current.as_mut()
            && pipe.write_all(&message).is_ok()
        {
            return Ok(None);
        }
        let mut child = dashboard_command()?
            .arg("--quick-preview")
            .stdin(Stdio::piped())
            .spawn()?;
        let mut pipe = child.stdin.take().context("Missing preview pipe")?;
        if let Err(error) = pipe.write_all(&message) {
            drop(pipe);
            let _ = child.wait();
            return Err(error.into());
        }
        *current = Some((child.id(), pipe));
        Ok(Some(child))
    }
}
