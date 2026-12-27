pub(super) mod helper;
pub(super) mod installation;

use super::manifest::{self, Artifact};
use anyhow::{Context, Result};
use semver::Version;
use serde::Deserialize;

pub(super) use super::unix::{FEED, STAGED_FILE};

#[derive(Deserialize)]
#[serde(transparent)]
pub(super) struct Platforms(std::collections::BTreeMap<String, Artifact>);

impl Platforms {
    pub(super) fn select(mut self, v: &Version) -> Result<(Artifact, String, &'static str)> {
        let package = clipp_protocol::installation::Package::running()?;
        let artifact = self
            .0
            .remove(package.platform())
            .context("Missing Linux release artifact")?;
        Ok((
            artifact,
            format!("clipp-rs-{v}-linux-x64.{}", package.extension()),
            package.platform(),
        ))
    }
}
