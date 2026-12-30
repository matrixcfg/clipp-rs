use anyhow::{Context, Result, bail, ensure};
use clipp_protocol::UpdateStatus;
use std::path::{Component, Path, PathBuf, Prefix};

pub(crate) struct Installation {
    executable: Option<PathBuf>,
    registered: Option<PathBuf>,
}

impl Installation {
    pub(crate) fn new(registered: Option<PathBuf>) -> Self {
        let executable = std::env::current_exe()
            .and_then(|path| path.canonicalize())
            .ok();
        Self {
            executable,
            registered,
        }
    }

    pub(crate) fn update_status(&self, mut status: UpdateStatus) -> UpdateStatus {
        let engine_directory = status
            .install_dir
            .take()
            .filter(|dir| status.installed && matches_executable(self.executable.as_deref(), dir));
        status.can_install &= engine_directory.is_some();
        status.install_dir = engine_directory.or_else(|| {
            self.registered
                .as_deref()
                .filter(|dir| matches_executable(self.executable.as_deref(), dir))
                .map(Path::to_path_buf)
        });
        status.installed = status.install_dir.is_some();
        if status.installed {
            status
        } else {
            UpdateStatus::default()
        }
    }
}

fn matches_executable(executable: Option<&Path>, directory: &Path) -> bool {
    executable.is_some_and(|path| path == directory.join("clipp-dashboard.exe"))
}

pub(crate) fn uninstall(status: &UpdateStatus, busy: bool) -> Result<()> {
    ensure!(status.installed, "This copy of clipp-rs is portable");
    ensure!(
        !busy && !clipp_protocol::installation_in_progress(),
        "Wait for the current update to finish"
    );
    let registered = clipp_protocol::installed_directory()
        .context("Could not verify the registered clipp-rs installation")?;
    let dashboard = std::env::current_exe()?.canonicalize()?;
    ensure!(
        matches_executable(Some(&dashboard), &registered),
        "Open Settings from the installed copy to uninstall clipp-rs"
    );
    let uninstaller = registered.join("Uninstall.exe");
    let launch_path = setup_path(&uninstaller)?;
    ensure!(
        launch_path
            .symlink_metadata()
            .is_ok_and(|entry| entry.is_file())
            && launch_path
                .canonicalize()
                .is_ok_and(|path| path == uninstaller),
        "Uninstall.exe is missing from this installation"
    );
    std::process::Command::new(launch_path)
        .spawn()
        .context("Could not open the clipp-rs uninstaller")?;
    Ok(())
}

fn setup_path(canonical: &Path) -> Result<PathBuf> {
    let mut components = canonical.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        bail!("The installed location could not be verified");
    };
    let Prefix::VerbatimDisk(drive) = prefix.kind() else {
        bail!("The installed location must be on a local drive");
    };
    // The NSIS uninstaller compares its directory with the registered DOS path.
    Ok(PathBuf::from(format!("{}:", char::from(drive))).join(components.as_path()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_receives_a_local_drive_path() {
        assert_eq!(
            setup_path(Path::new(r"\\?\D:\My apps\clipp-rs\Uninstall.exe")).unwrap(),
            Path::new(r"D:\My apps\clipp-rs\Uninstall.exe")
        );
        assert!(setup_path(Path::new(r"\\?\UNC\server\share\Uninstall.exe")).is_err());
    }

    #[test]
    fn verified_local_installation_still_exposes_uninstall_without_engine_status() {
        let directory = Path::new(r"\\?\D:\My apps\clipp-rs");
        let executable = directory.join("clipp-dashboard.exe");
        assert!(matches_executable(Some(executable.as_path()), directory));
        assert!(!matches_executable(
            Some(directory.join("clipp-portable.exe").as_path()),
            directory
        ));
        let mut installation = Installation {
            executable: Some(executable),
            registered: Some(directory.to_owned()),
        };
        let status = installation.update_status(UpdateStatus::default());
        assert!(status.installed && !status.can_install);
        assert_eq!(status.install_dir.as_deref(), Some(directory));
        let copied = Path::new(r"\\?\D:\Portable\clipp-dashboard.exe");
        installation.executable = Some(copied.to_owned());
        let status = installation.update_status(UpdateStatus::default());
        assert!(!status.installed && !status.can_install);
    }

    #[test]
    fn only_a_matching_engine_can_offer_updates() {
        let directory = Path::new(r"\\?\D:\My apps\clipp-rs");
        let installation = Installation {
            executable: Some(directory.join("clipp-dashboard.exe")),
            registered: Some(directory.to_owned()),
        };
        let mut status = UpdateStatus {
            installed: true,
            can_install: true,
            install_dir: Some(directory.to_owned()),
            ..Default::default()
        };
        assert!(installation.update_status(status.clone()).can_install);
        status.install_dir = Some(r"\\?\D:\Other copy".into());
        let status = installation.update_status(status);
        assert!(status.installed && !status.can_install);
        assert_eq!(status.install_dir.as_deref(), Some(directory));
    }
}
