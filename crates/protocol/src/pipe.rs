mod frame;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as transport;
#[cfg(unix)]
pub use unix::runtime_dir;
#[cfg(windows)]
use windows as transport;
#[cfg(windows)]
pub use windows::{current_user_sid, verify_pipe_server};

use crate::Command;
use anyhow::{Context, Result, bail};
use frame::{read, write};
use serde_json::Value;
use std::{ffi::OsString, sync::Arc, time::Duration};
use tokio::{
    runtime::Builder,
    sync::{Semaphore, oneshot},
    time::timeout,
};

pub fn scope() -> Result<String> {
    parse_scope(std::env::var_os("CLIPP_SCOPE"))
}

fn parse_scope(value: Option<OsString>) -> Result<String> {
    let Some(value) = value else {
        return Ok("app".into());
    };
    value
        .into_string()
        .ok()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 40
                && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
        .context("Invalid CLIPP_SCOPE")
}

fn deadline(cmd: &Command) -> Duration {
    match cmd {
        #[cfg(target_os = "macos")]
        Command::RequestCaptureAccess => Duration::from_secs(60),
        Command::Configure { .. } | Command::StartSession { .. } | Command::StopSession => {
            Duration::from_secs(60)
        }
        _ => Duration::from_secs(8),
    }
}
pub fn request(cmd: &Command) -> Result<Value> {
    request_to(cmd, None)
}

// Older engines restart their render counter at one. Check the peer on the
// connection that will carry Cancel, leaving the v1 command unchanged.
pub fn cancel_render(pid: u32, token: u64) -> Result<()> {
    request_to(&Command::CancelRender { token }, Some(pid)).map(drop)
}

fn request_to(cmd: &Command, pid: Option<u32>) -> Result<Value> {
    let rt = Builder::new_current_thread().enable_all().build()?;
    rt.block_on(async {
        let mut pipe = transport::open().await?;
        if let Some(pid) = pid
            && transport::server_pid(&pipe)? != pid
        {
            bail!("The recorder has restarted");
        }
        timeout(deadline(cmd) + Duration::from_secs(1), async {
            write(&mut pipe, cmd).await?;
            match read::<Result<Value, String>>(&mut pipe).await? {
                Ok(v) => Ok(v),
                Err(e) => bail!("{e}"),
            }
        })
        .await
        .context("Engine request timed out")?
    })
}

pub type Response = oneshot::Sender<Result<Value, String>>;
const MAX_CONNECTIONS: u32 = 8;

// One request per connection. Each slow or disconnected peer has a fixed deadline.
pub fn serve(
    mut shutdown: oneshot::Receiver<()>,
    dispatch: impl Fn(Command, Response) + Send + Sync + 'static,
) -> Result<()> {
    let rt = Builder::new_current_thread().enable_all().build()?;
    rt.block_on(async {
        let mut listener = transport::Listener::bind()?;
        let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS as usize));
        let dispatch = Arc::new(dispatch);
        loop {
            let mut peer = tokio::select! {
                biased;
                _ = &mut shutdown => break,
                peer = listener.accept() => peer?,
            };
            let Ok(permit) = slots.clone().try_acquire_owned() else {
                continue;
            };
            let dispatch = dispatch.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let result = match timeout(Duration::from_secs(3), read::<Command>(&mut peer)).await
                {
                    Ok(Ok(cmd)) => {
                        let limit = deadline(&cmd);
                        let (tx, rx) = oneshot::channel();
                        dispatch(cmd, tx);
                        match timeout(limit, rx).await {
                            Ok(Ok(response)) => response,
                            Ok(Err(_)) => Err("Engine is stopping".into()),
                            Err(_) => {
                                Err("Engine command timed out; check status before retrying".into())
                            }
                        }
                    }
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(_) => return,
                };
                let _ = timeout(Duration::from_secs(3), frame::reply(&mut peer, &result)).await;
            });
        }
        // Release the endpoint before draining admitted replies, including
        // the acknowledgement for Quit. A partial frame must not delay exit
        // for its full read deadline.
        drop(listener);
        let _ = timeout(
            Duration::from_millis(250),
            slots.acquire_many(MAX_CONNECTIONS),
        )
        .await;
        Ok(())
    })
}

#[test]
fn scope_defaults_only_when_absent() {
    assert_eq!(parse_scope(None).unwrap(), "app");
    assert_eq!(parse_scope(Some("Test-42".into())).unwrap(), "Test-42");

    #[cfg(windows)]
    let invalid = <OsString as std::os::windows::ffi::OsStringExt>::from_wide(&[0xd800]);
    #[cfg(unix)]
    let invalid = <OsString as std::os::unix::ffi::OsStringExt>::from_vec(vec![0xff]);
    for value in [invalid, "".into(), "bad/name".into(), "a".repeat(41).into()] {
        let error = parse_scope(Some(value)).unwrap_err();
        assert_eq!(format!("{error:#}"), "Invalid CLIPP_SCOPE");
    }
}
