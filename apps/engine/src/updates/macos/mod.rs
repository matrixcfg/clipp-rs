pub(super) mod helper;
pub(super) mod installation;

use super::manifest::{self, Artifact};
use anyhow::Result;
use semver::Version;
use serde::Deserialize;

pub(super) use super::unix::{FEED, STAGED_FILE};

// Deserialize just this build's entry so duplicate keys are an error.
#[derive(Deserialize)]
pub(super) struct Platforms {
    #[cfg_attr(target_arch = "aarch64", serde(rename = "macos-aarch64-dmg"))]
    #[cfg_attr(target_arch = "x86_64", serde(rename = "macos-x86_64-dmg"))]
    image: Artifact,
}

#[cfg(target_arch = "aarch64")]
const MAC_IMAGE: (&str, &str) = ("arm64", "macos-aarch64-dmg");
#[cfg(target_arch = "x86_64")]
const MAC_IMAGE: (&str, &str) = ("x64", "macos-x86_64-dmg");

impl Platforms {
    pub(super) fn select(self, v: &Version) -> Result<(Artifact, String, &'static str)> {
        let (arch, purpose) = MAC_IMAGE;
        Ok((
            self.image,
            format!("clipp-rs-{v}-macos-{arch}.dmg"),
            purpose,
        ))
    }
}

#[test]
fn disk_image_matches_the_build_architecture_and_signature_purpose() -> Result<()> {
    use super::manifest::{asset, parse, parse_key, version};

    let signatures: serde_json::Value = serde_json::from_str(include_str!("test-signatures.json"))?;
    let key = parse_key(signatures["key"].as_str().unwrap())?;
    let tag = version("1.2.3-beta.10")?;
    let (arch, platform) = MAC_IMAGE;
    let other = if arch == "arm64" { "x64" } else { "arm64" };
    let metadata = |file: &str, signature: &str| {
        serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2, "version": tag.to_string(),
            "platforms": { (platform): {
                "url": asset(&tag, &format!("clipp-rs-{tag}-macos-{file}.dmg")),
                "signature": signatures[signature]
            }}
        }))
    };
    let json = metadata(arch, arch)?;
    let image = parse(&json, &tag)?;
    image.verify_setup(format!("test {arch}").as_bytes(), &key, || Ok(()))?;
    assert!(
        image
            .verify_setup("changed".as_bytes(), &key, || Ok(()))
            .is_err()
    );
    assert!(parse(&metadata(other, arch)?, &tag).is_err());
    assert!(parse(&metadata(arch, other)?, &tag).is_err());
    assert!(parse(&json, &version("1.2.3")?).is_err());
    Ok(())
}
