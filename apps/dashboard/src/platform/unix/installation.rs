use clipp_protocol::UpdateStatus;
use std::path::PathBuf;

pub(crate) struct Installation {
    registered: Option<PathBuf>,
}

impl Installation {
    pub(crate) fn new(registered: Option<PathBuf>) -> Self {
        Self { registered }
    }

    pub(crate) fn update_status(&self, mut status: UpdateStatus) -> UpdateStatus {
        let Some(location) = self.registered.as_deref() else {
            return UpdateStatus::default();
        };
        if status.install_dir.as_deref() != Some(location) {
            return UpdateStatus {
                installed: true,
                install_dir: Some(location.to_owned()),
                // A read-only installation can explain how to enable updates,
                // but must never expose an offer from another running copy.
                message: if status.install_dir.is_none() && !status.can_install {
                    status.message
                } else {
                    String::new()
                },
                ..UpdateStatus::default()
            };
        }
        status.installed = true;
        status
    }
}
