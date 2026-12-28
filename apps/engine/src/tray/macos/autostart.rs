//! Per-user background launch. Only packaged production copies can register.
use anyhow::{Context, Result, bail, ensure};
use clipp_protocol::MACOS_LOGIN_APPROVAL_NOTICE;
use std::{ffi::CString, os::unix::ffi::OsStrExt};

const AGENT: &str = "Contents/Library/LaunchAgents/com.github.ohne-b.clipp-rs.plist";
const REGISTRATION_UNAVAILABLE: &str = "Login startup needs the installed clipp-rs app";
const CHANGE_FAILED: &str =
    "Could not change login startup. Check the installed app and Login Items in System Settings";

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

pub(crate) fn report(capture: &mut serde_json::Value, last_event: &mut String) {
    report_registration(registration(), capture, last_event);
}

fn report_registration(
    state: Option<Registration>,
    capture: &mut serde_json::Value,
    last_event: &mut String,
) {
    // The recorder outlives the dashboard. Reconcile its retained prompt with the
    // same snapshot as the switch, including changes made in System Settings.
    if state != Some(Registration::Pending) && last_event == MACOS_LOGIN_APPROVAL_NOTICE {
        last_event.clear();
    }
    if let Some(state) = state {
        capture["start_at_login"] = (state == Registration::Enabled).into();
        capture["start_at_login_pending"] = (state == Registration::Pending).into();
    }
}

pub(crate) fn set(value: bool, last_event: &mut String) -> Result<()> {
    change(value, last_event, registration, |enabled| unsafe {
        clipp_login_set(enabled)
    })
}

fn change(
    enabled: bool,
    last_event: &mut String,
    read: impl Fn() -> Option<Registration>,
    write: impl FnOnce(bool) -> bool,
) -> Result<()> {
    use Registration::*;
    // System Settings can change the item between the dashboard poll and this command.
    let before = read().context(REGISTRATION_UNAVAILABLE)?;
    let (ok, state) = if enabled == (before != Absent) {
        (true, Some(before))
    } else {
        (write(enabled), read())
    };
    match (enabled, state) {
        (true, Some(Pending)) => bail!(MACOS_LOGIN_APPROVAL_NOTICE),
        (true, Some(Enabled)) | (false, Some(Absent)) if ok => {
            if last_event == REGISTRATION_UNAVAILABLE || last_event == CHANGE_FAILED {
                last_event.clear();
            }
            Ok(())
        }
        _ => bail!(CHANGE_FAILED),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CHANGE_FAILED, MACOS_LOGIN_APPROVAL_NOTICE, REGISTRATION_UNAVAILABLE, Registration::*,
        change, report_registration,
    };
    use std::cell::Cell;

    #[test]
    fn pending_login_item_can_be_cancelled_without_requesting_approval_again() {
        let state = Cell::new(Absent);
        let read = || Some(state.get());
        let mut last = String::new();
        let notice = change(true, &mut last, read, |enabled| {
            assert!(enabled);
            state.set(Pending);
            true
        })
        .unwrap_err();
        assert!(notice.to_string().contains("Login Items & Extensions"));
        let retry = change(true, &mut last, read, |_| unreachable!()).unwrap_err();
        assert_eq!(retry.to_string(), notice.to_string());

        last = notice.to_string();
        let mut capture = serde_json::json!({});
        report_registration(read(), &mut capture, &mut last);
        assert_eq!(last, MACOS_LOGIN_APPROVAL_NOTICE);
        assert_eq!(capture["start_at_login_pending"], true);
        assert_eq!(capture["start_at_login"], false);

        change(false, &mut last, read, |enabled| {
            assert!(!enabled);
            state.set(Absent);
            true
        })
        .unwrap();
        change(false, &mut last, read, |_| unreachable!()).unwrap();

        // The dashboard may close before seeing a single status after cancellation.
        let mut reopened = serde_json::json!({});
        report_registration(read(), &mut reopened, &mut last);
        assert_eq!(reopened["start_at_login_pending"], false);
        assert_eq!(reopened["start_at_login"], false);
        assert!(last.is_empty());
    }

    #[test]
    fn successful_cancel_retry_retires_the_failure_before_reopen() {
        check_cancel_retry(None, REGISTRATION_UNAVAILABLE);
        check_cancel_retry(Some(Pending), CHANGE_FAILED);
    }

    fn check_cancel_retry(initial: Option<super::Registration>, expected: &str) {
        let mut last = String::new();
        let error = change(false, &mut last, || initial, |_| false).unwrap_err();
        last = format!("{error:#}");

        let state = Cell::new(Pending);
        let read = || Some(state.get());
        let mut capture = serde_json::json!({});
        report_registration(read(), &mut capture, &mut last);
        assert_eq!(capture["start_at_login_pending"], true);
        assert_eq!(last, expected);

        change(false, &mut last, read, |_| {
            state.set(Absent);
            true
        })
        .unwrap();
        let mut reopened = serde_json::json!({});
        report_registration(read(), &mut reopened, &mut last);
        assert_eq!(reopened["start_at_login_pending"], false);
        assert_eq!(reopened["start_at_login"], false);
        assert!(last.is_empty());
    }

    #[test]
    fn system_approval_retires_only_the_login_prompt() {
        let mut last = MACOS_LOGIN_APPROVAL_NOTICE.to_owned();
        let mut capture = serde_json::json!({});
        report_registration(Some(Enabled), &mut capture, &mut last);
        assert_eq!(capture["start_at_login_pending"], false);
        assert_eq!(capture["start_at_login"], true);
        assert!(last.is_empty());

        last = "Capture error: source disconnected".into();
        for state in [Some(Absent), Some(Enabled), Some(Pending), None] {
            report_registration(state, &mut capture, &mut last);
            assert_eq!(last, "Capture error: source disconnected");
        }
    }

    #[test]
    fn login_item_changes_follow_system_settings_and_check_os_results() {
        let state = Cell::new(Some(Enabled));
        let read = || state.get();
        let mut last = String::from("Capture error: source disconnected");
        change(true, &mut last, read, |_| unreachable!()).unwrap();
        let mut apply = |enabled, after, ok| {
            change(enabled, &mut last, read, |requested| {
                assert_eq!(requested, enabled);
                state.set(after);
                ok
            })
        };

        apply(false, Some(Absent), true).unwrap();
        assert!(apply(true, Some(Absent), true).is_err());
        apply(true, Some(Enabled), true).unwrap();

        state.set(Some(Pending));
        assert!(apply(false, Some(Pending), false).is_err());
        assert!(apply(false, Some(Enabled), true).is_err());
        assert!(apply(false, Some(Absent), false).is_err());
        assert!(apply(true, None, true).is_err());
        assert!(change(true, &mut last, read, |_| unreachable!()).is_err());
        assert_eq!(last, "Capture error: source disconnected");
    }
}
