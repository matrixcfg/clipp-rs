use crate::linux::Desktop;
use anyhow::{Context, Result};
use clipp_protocol::Settings;

// Store the desktop alongside its settings in the same atomic replacement.
// The v1 settings on the command socket keep their existing strict schema.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Saved<T> {
    capture_desktop: Option<Desktop>,
    #[serde(flatten)]
    settings: T,
}

pub(super) fn decode(json: &str) -> Result<(Settings, Option<&'static str>)> {
    let mut saved: Saved<Settings> = serde_json::from_str(json).context("Invalid settings.json")?;
    saved.settings.validate()?;
    let notice = Desktop::current().restore(saved.capture_desktop, &mut saved.settings);
    Ok((saved.settings, notice))
}

pub(super) fn encode(settings: &Settings) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec_pretty(&Saved {
        capture_desktop: Some(Desktop::current()),
        settings,
    })
}

#[test]
fn replay_requires_a_known_desktop_in_the_saved_file() -> Result<()> {
    let settings = Settings {
        target: "display:0".into(),
        replay_enabled: true,
        ..Settings::default()
    };
    let saved = String::from_utf8(encode(&settings)?)?;
    assert_eq!(decode(&saved)?, (settings.clone(), None));

    let legacy = serde_json::to_string(&settings)?;
    let (restored, notice) = decode(&legacy)?;
    assert!(!restored.replay_enabled);
    assert!(notice.is_some());
    Ok(())
}
