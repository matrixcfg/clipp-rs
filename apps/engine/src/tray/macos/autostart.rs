//! Per-user background launch. Only packaged production copies can register.
use anyhow::{Result, bail, ensure};
use std::{ffi::CString, os::unix::ffi::OsStrExt};

const AGENT: &str = "Contents/Library/LaunchAgents/com.github.ohne-b.clipp-rs.plist";

unsafe extern "C" {
    fn clipp_login_state() -> i32;
    fn clipp_login_set(enabled: bool) -> i32;
    fn clipp_check_application(path: *const std::ffi::c_char) -> bool;
}

pub(crate) fn check_application() -> Result<()> {
    let app = clipp_protocol::installed_directory()?;
    let path = CString::new(app.as_os_str().as_bytes())?;
    ensure!(app.join(AGENT).is_file(), "Missing login agent");
    ensure!(
        unsafe { clipp_check_application(path.as_ptr()) },
        "The recorder could not identify its enclosing app and privacy descriptions"
    );
    Ok(())
}

pub(crate) fn enabled() -> Option<bool> {
    if clipp_protocol::scope().ok()? != "app" {
        return None;
    }
    let app = clipp_protocol::installed_directory().ok()?;
    if !app.join(AGENT).is_file() {
        return None;
    }
    match unsafe { clipp_login_state() } {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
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
