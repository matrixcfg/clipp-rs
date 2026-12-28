//! Per-user background launch. Only packaged production copies can register.
use anyhow::{Context, Result, bail, ensure};
use std::{ffi::CString, os::unix::ffi::OsStrExt};

const AGENT: &str = "Contents/Library/LaunchAgents/com.github.ohne-b.clipp-rs.plist";

unsafe extern "C" {
    fn clipp_login_state() -> i32;
    fn clipp_login_set(enabled: bool) -> bool;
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Registration {
    Absent,
    Enabled,
    Pending,
}

fn registration() -> Option<Registration> {
    if clipp_protocol::scope().ok()? != "app" {
        return None;
    }
    let app = clipp_protocol::installed_directory().ok()?;
    if !app.join(AGENT).is_file() {
        return None;
    }
    match unsafe { clipp_login_state() } {
        0 => Some(Registration::Absent),
        1 => Some(Registration::Enabled),
        2 => Some(Registration::Pending),
        _ => None,
    }
}

pub(crate) fn report(capture: &mut serde_json::Value) {
    if let Some(state) = registration() {
        capture["start_at_login"] = (state == Registration::Enabled).into();
        capture["start_at_login_pending"] = (state == Registration::Pending).into();
    }
}

pub(crate) fn set(value: bool) -> Result<()> {
    change(value, registration, |enabled| unsafe {
        clipp_login_set(enabled)
    })
}

fn change(
    enabled: bool,
    read: impl Fn() -> Option<Registration>,
    write: impl FnOnce(bool) -> bool,
) -> Result<()> {
    use Registration::*;
    // System Settings can change the item between the dashboard poll and this command.
    let before = read().context("Login startup needs the installed clipp-rs app")?;
    let (ok, state) = if enabled == (before != Absent) {
        (true, Some(before))
    } else {
        (write(enabled), read())
    };
    match (enabled, state) {
        (true, Some(Pending)) => {
            bail!("Allow clipp-rs in System Settings → General → Login Items & Extensions")
        }
        (true, Some(Enabled)) | (false, Some(Absent)) if ok => Ok(()),
        _ => bail!(
            "Could not change login startup. Check the installed app and Login Items in System Settings"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{Registration::*, change};
    use std::cell::Cell;

    #[test]
    fn pending_login_item_can_be_cancelled_without_requesting_approval_again() {
        let state = Cell::new(Absent);
        let read = || Some(state.get());
        let notice = change(true, read, |enabled| {
            assert!(enabled);
            state.set(Pending);
            true
        })
        .unwrap_err();
        assert!(notice.to_string().contains("Login Items & Extensions"));
        let retry = change(true, read, |_| unreachable!()).unwrap_err();
        assert_eq!(retry.to_string(), notice.to_string());

        change(false, read, |enabled| {
            assert!(!enabled);
            state.set(Absent);
            true
        })
        .unwrap();
        change(false, read, |_| unreachable!()).unwrap();
    }

    #[test]
    fn login_item_changes_follow_system_settings_and_check_os_results() {
        let state = Cell::new(Some(Enabled));
        let read = || state.get();
        let apply = |enabled, after, ok| {
            change(enabled, read, |requested| {
                assert_eq!(requested, enabled);
                state.set(after);
                ok
            })
        };

        change(true, read, |_| unreachable!()).unwrap();
        apply(false, Some(Absent), true).unwrap();
        assert!(apply(true, Some(Absent), true).is_err());
        apply(true, Some(Enabled), true).unwrap();

        state.set(Some(Pending));
        assert!(apply(false, Some(Pending), false).is_err());
        assert!(apply(false, Some(Enabled), true).is_err());
        assert!(apply(false, Some(Absent), false).is_err());
        assert!(apply(true, None, true).is_err());
        assert!(change(true, read, |_| unreachable!()).is_err());
    }
}
