use anyhow::{Context, Result, ensure};
use clipp_protocol::Status;
use std::{
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

// Linux may need a screen sharing grant, a first frame and encoder startup
// before the recorder opens its command socket. Allow the same time as Configure.
#[cfg(target_os = "linux")]
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(windows)]
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn connect(closing: &Receiver<()>) -> Result<Status> {
    if let Ok(status) = super::status() {
        return Ok(status);
    }
    ensure!(
        !clipp_protocol::installation_in_progress(),
        "clipp-rs is installing an update"
    );
    let mut child = clipp_protocol::installation::engine_command()?
        .arg("--background")
        .spawn()
        .context("Start the recorder")?;
    wait_for_recorder(closing, STARTUP_TIMEOUT, || {
        if let Ok(status) = super::status() {
            return Ok(Some(status));
        }
        // A successful exit can mean an earlier launch owns the library.
        if let Some(exit) = child.try_wait()? {
            ensure!(
                exit.success(),
                "The recorder stopped during startup ({exit})"
            );
        }
        Ok(None)
    })
}

fn wait_for_recorder<T>(
    closing: &Receiver<()>,
    timeout: Duration,
    mut poll: impl FnMut() -> Result<Option<T>>,
) -> Result<T> {
    let started = Instant::now();
    let mut regular = Duration::ZERO;
    loop {
        let before = started.elapsed();
        if let Some(ready) = poll()? {
            return Ok(ready);
        }
        let elapsed = started.elapsed();
        let remaining = timeout.saturating_sub(elapsed);
        ensure!(!remaining.is_zero(), "The recorder did not become ready");
        let delay = remaining.min(retry_delay(before, elapsed, &mut regular));
        if closing.recv_timeout(delay) != Err(RecvTimeoutError::Timeout) {
            anyhow::bail!("Dashboard closed during recorder startup");
        }
    }
}

fn retry_delay(before: Duration, elapsed: Duration, regular: &mut Duration) -> Duration {
    // Keep the regular schedule even if an extra check runs late. Skip missed
    // slots and charge only the regular request's own time to the next retry.
    if before >= *regular {
        while *regular <= before {
            *regular += Duration::from_millis(150);
        }
        *regular += elapsed - before;
    }
    for millis in [15, 30, 60, 90, 120, 200, 250] {
        let at = Duration::from_millis(millis);
        if elapsed < at && at < *regular {
            return at - elapsed;
        }
    }
    regular.saturating_sub(elapsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn early_retries_skip_missed_checks_and_settle_at_the_normal_interval() {
        let ms = Duration::from_millis;
        let mut regular = Duration::ZERO;
        let mut delay = |start, end| retry_delay(ms(start), ms(end), &mut regular);
        assert_eq!(delay(0, 0), ms(15));
        assert_eq!(delay(15, 30), ms(30));
        assert_eq!(delay(60, 135), ms(15));
        assert_eq!(delay(150, 150), ms(50));
        assert_eq!(delay(200, 201), ms(49));
        // A slow extra request ran through the 300 ms poll. Retry immediately.
        assert_eq!(delay(250, 305), ms(0));
        assert_eq!(delay(305, 306), ms(145));
        assert_eq!(delay(451, 452), ms(150));
        assert_eq!(delay(970, 971), ms(82));
    }

    #[test]
    fn extra_checks_preserve_the_last_poll_before_renderer_selection() {
        // A 10 ms launch and 1 ms per request put the last regular poll at
        // 1,973 ms. Restarting the cadence at 300 ms can miss that reply.
        let ms = Duration::from_millis;
        for extra_cost in [1, 60, 120] {
            let mut regular = Duration::ZERO;
            let mut elapsed = Duration::ZERO;
            while ms(10) + elapsed < ms(1962) {
                let before = elapsed;
                elapsed += if before == ms(120) {
                    ms(extra_cost)
                } else {
                    ms(1)
                };
                elapsed += retry_delay(before, elapsed, &mut regular);
            }
            assert_eq!(ms(10) + elapsed + ms(1), ms(1974));
        }
    }

    #[test]
    fn pending_launch_retries_status_until_ready() -> Result<()> {
        let (_open, closing) = mpsc::channel();
        let mut replies = [None, Some(42)].into_iter();
        let pid = wait_for_recorder(&closing, STARTUP_TIMEOUT, || Ok(replies.next().unwrap()))?;
        assert_eq!(pid, 42);
        Ok(())
    }

    #[test]
    fn close_timeout_and_failed_launch_end_the_wait() {
        let (open, closing) = mpsc::channel();
        let pending = || Ok(None::<u32>);
        let timeout = wait_for_recorder(&closing, Duration::ZERO, pending).unwrap_err();
        assert!(timeout.to_string().contains("did not become ready"));
        let failed =
            wait_for_recorder::<u32>(&closing, STARTUP_TIMEOUT, || anyhow::bail!("failed"));
        assert_eq!(failed.unwrap_err().to_string(), "failed");
        drop(open);
        let closed = wait_for_recorder(&closing, STARTUP_TIMEOUT, pending).unwrap_err();
        assert!(closed.to_string().contains("Dashboard closed"));
    }
}
