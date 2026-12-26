//! Per-user background launch. Only packaged production copies can register.
use anyhow::{Result, bail, ensure};

unsafe extern "C" {
    fn clipp_login_state() -> i32;
    fn clipp_login_set(enabled: bool) -> i32;
}

pub(crate) fn enabled() -> Option<bool> {
    if clipp_protocol::scope().ok()? != "app" {
        return None;
    }
    let app = clipp_protocol::installed_directory().ok()?;
    if !app
        .join("Contents/Library/LaunchAgents/com.github.ohne-b.clipp-rs.plist")
        .is_file()
    {
        return None;
    }
    Some(unsafe { clipp_login_state() } == 1)
}

pub(crate) fn set(value: bool) -> Result<()> {
    ensure!(
        enabled().is_some(),
        "Login startup needs the installed clipp-rs app"
    );
    match unsafe { clipp_login_set(value) } {
        0 => Ok(()),
        1 => bail!("Allow clipp-rs in System Settings → General → Login Items & Extensions"),
        _ => bail!(
            "Could not change login startup. Check the installed app and Login Items in System Settings"
        ),
    }
}
