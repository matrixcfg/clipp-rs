pub(super) mod helper;
pub(super) mod installation;
mod launcher;
#[cfg(test)]
mod tests;

use super::manifest::{self, Artifact};
use anyhow::Result;
use semver::Version;
use serde::Deserialize;

pub(super) const FEED: &str = "latest.json";
pub(super) const STAGED_FILE: &str = "setup.exe";

#[derive(Deserialize)]
pub(super) struct Platforms {
    #[serde(rename = "windows-x86_64-nsis")]
    windows: Artifact,
}

impl Platforms {
    pub(super) fn select(self, v: &Version) -> Result<(Artifact, String, &'static str)> {
        Ok((
            self.windows,
            format!("clipp-rs-{v}-windows-x64-setup.exe"),
            "desktop",
        ))
    }
}
