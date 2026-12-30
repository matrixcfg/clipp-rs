use anyhow::{Context, Result, ensure};
use clipp_protocol::Status;
use std::{
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

// Unix recorders may need a sharing grant, a first frame and encoder startup
// before the recorder opens its command socket. Allow the same time as Configure.
#[cfg(unix)]
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(windows)]
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

pub(in crate::platform) fn start_recorder() -> Result<std::process::Child> {
    clipp_protocol::installation::engine_command()?
        .arg("--background")
        .spawn()
        .context("Start the recorder")
}

pub(super) fn connect(closing: &Receiver<()>) -> Result<Status> {
    if let Ok(status) = super::status() {
        return Ok(status);
    }
    ensure!(
        !clipp_protocol::installation_in_progress(),
        "clipp-rs is installing an update"
    );
    let mut child = start_recorder()?;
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
    let mut retries = Retries::default();
    loop {
        let before = started.elapsed();
        if let Some(ready) = poll()? {
            return Ok(ready);
        }
        let elapsed = started.elapsed();
        let remaining = timeout.saturating_sub(elapsed);
        ensure!(!remaining.is_zero(), "The recorder did not become ready");
        let delay = remaining.min(retries.delay(before, elapsed));
        if closing.recv_timeout(delay) != Err(RecvTimeoutError::Timeout) {
            anyhow::bail!("Dashboard closed during recorder startup");
        }
    }
}

#[derive(Default)]
struct Retries {
    regular: Duration,
    catch_up: bool,
}

impl Retries {
    fn delay(&mut self, before: Duration, elapsed: Duration) -> Duration {
        const INTERVAL: Duration = Duration::from_millis(150);
        if self.catch_up {
            // Resume the regular cadence after an extra request overran one
            // or more slots. Each slot includes the regular request itself.
            let period = INTERVAL + (elapsed - before);
            while self.regular <= elapsed {
                self.regular += period;
            }
            self.catch_up = false;
        } else if before >= self.regular {
            // A normal request gets its full wait, even after a late wake.
            self.regular = elapsed + INTERVAL;
        } else if elapsed >= self.regular {
            self.catch_up = true;
            return Duration::ZERO;
        }
        for millis in [15, 30, 60, 90, 120, 200, 250] {
            let at = Duration::from_millis(millis);
            if elapsed < at && at < self.regular {
                return at - elapsed;
            }
        }
        self.regular - elapsed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn early_retries_skip_missed_checks_and_settle_at_the_normal_interval() {
        let ms = Duration::from_millis;
        let mut retries = Retries::default();
        let mut delay = |start, end| retries.delay(ms(start), ms(end));
        assert_eq!(delay(0, 0), ms(15));
        assert_eq!(delay(15, 30), ms(30));
        assert_eq!(delay(60, 135), ms(15));
        assert_eq!(delay(150, 150), ms(50));
        assert_eq!(delay(200, 201), ms(49));
        // A slow extra request ran through the 300 ms poll. Retry immediately.
        assert_eq!(delay(250, 305), ms(0));
        assert_eq!(delay(305, 306), ms(145));
        assert_eq!(delay(451, 452), ms(150));
        assert_eq!(delay(970, 971), ms(150));
    }

    #[test]
    fn extra_checks_preserve_the_last_poll_before_renderer_selection() {
        // A 10 ms launch and 1 ms per request put the last regular poll at
        // 1,973 ms. Restarting the cadence at 300 ms can miss that reply.
        let ms = Duration::from_millis;
        for (extra_cost, late_wake, ready, reply) in [
            (1, 0, 1962, 1974),
            (60, 0, 1962, 1974),
            (120, 0, 1962, 1974),
            (1, 12, 1980, 1986),
            (60, 12, 1980, 1986),
        ] {
            let mut retries = Retries::default();
            let mut elapsed = Duration::ZERO;
            while ms(10) + elapsed < ms(ready) {
                let before = elapsed;
                elapsed += if before == ms(120) {
                    ms(extra_cost)
                } else {
                    ms(1)
                };
                elapsed += retries.delay(before, elapsed);
                if elapsed == ms(453) {
                    elapsed += ms(late_wake);
                }
            }
            assert_eq!(ms(10) + elapsed + ms(1), ms(reply));
        }
    }

    #[test]
    fn a_slow_extra_request_can_span_multiple_regular_polls() {
        let ms = Duration::from_millis;
        // With 2 ms requests, regular polls start every 152 ms. Regardless
        // of how many the extra request spans, the last pre-deadline poll
        // starts at 1,976 ms (1,986 ms including the 10 ms launch).
        for cost in 1..=1_000 {
            let mut retries = Retries::default();
            let mut at = Duration::ZERO;
            while at < ms(1975) {
                let end = at + ms(if at == ms(120) { cost } else { 2 });
                at = end + retries.delay(at, end);
            }
            assert_eq!(at, ms(1976), "extra request took {cost} ms");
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
