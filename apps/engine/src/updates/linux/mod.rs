pub(super) mod helper;
pub(super) mod installation;

use super::manifest::{self, Artifact};
use anyhow::{Context, Result};
use clipp_protocol::installation::Package;
use semver::Version;
use serde::Deserialize;

pub(super) use super::unix::{FEED, STAGED_FILE};

#[derive(Deserialize)]
#[serde(transparent)]
pub(super) struct Platforms(std::collections::BTreeMap<String, Artifact>);

impl Platforms {
    pub(super) fn select(self, v: &Version) -> Result<(Artifact, String, &'static str)> {
        self.for_package(v, &Package::running()?)
    }

    fn for_package(
        mut self,
        v: &Version,
        package: &Package,
    ) -> Result<(Artifact, String, &'static str)> {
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

#[test]
fn each_package_requires_its_own_artifact_and_signature_purpose() -> Result<()> {
    let version = Version::new(1, 2, 3);
    let feed = serde_json::json!({
        "linux-x86_64-deb": { "url": "debian", "signature": "one" },
        "linux-x86_64-appimage": { "url": "image", "signature": "two" }
    });
    for (package, key, extension) in [
        (Package::Debian, "linux-x86_64-deb", "deb"),
        (
            Package::AppImage("/tmp/clipp.AppImage".into()),
            "linux-x86_64-appimage",
            "AppImage",
        ),
    ] {
        let platforms: Platforms = serde_json::from_value(feed.clone())?;
        let (artifact, filename, purpose) = platforms.for_package(&version, &package)?;
        assert_eq!(
            artifact,
            serde_json::from_value::<Artifact>(feed[key].clone())?
        );
        assert_eq!(filename, format!("clipp-rs-1.2.3-linux-x64.{extension}"));
        assert_eq!(purpose, key);

        let mut missing = feed.clone();
        missing.as_object_mut().unwrap().remove(key);
        let platforms: Platforms = serde_json::from_value(missing)?;
        assert!(platforms.for_package(&version, &package).is_err());
    }
    Ok(())
}
