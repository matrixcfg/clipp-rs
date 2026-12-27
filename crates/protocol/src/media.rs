#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::{media_command, media_dir};
#[cfg(windows)]
pub use windows::{media_command, media_dir, supervise};

use std::{
    io::{self, Read},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub fn executable(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

pub fn run_media(
    command: &mut Command,
    name: &str,
    timeout: Duration,
    completed: impl Fn() -> bool,
    read_output: impl FnOnce(std::process::ChildStdout) -> io::Result<Vec<u8>> + Send,
) -> Result<Vec<u8>, String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("{name}: {error}"))?;
    #[cfg(windows)]
    let guard = supervise(&mut child).map_err(|error| error.to_string())?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    thread::scope(|scope| {
        let stdout = scope.spawn(move || read_output(stdout));
        let stderr = scope.spawn(move || read_limited(stderr, 4096));
        let deadline = Instant::now() + timeout;
        let status = (|| loop {
            if completed() {
                return Ok(None);
            }
            if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
                return Ok(Some(status));
            }
            if Instant::now() >= deadline {
                return Err(format!("{name} exceeded its time limit"));
            }
            thread::sleep(Duration::from_millis(20));
        })();
        if !matches!(status, Ok(Some(_))) {
            let _ = child.kill();
            let _ = child.wait();
        }
        #[cfg(windows)]
        drop(guard);
        let status = status?;
        let stdout = stdout.join().unwrap().map_err(|error| error.to_string())?;
        let stderr = stderr.join().unwrap().map_err(|error| error.to_string())?;
        if status.is_none_or(|status| status.success()) {
            return Ok(stdout);
        }
        let stderr = String::from_utf8_lossy(&stderr);
        let reason = stderr.trim().chars().take(500).collect::<String>();
        Err(format!("{name} exited with {}. {reason}", status.unwrap()))
    })
}

pub fn read_limited(stream: impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut result = Vec::new();
    stream.take((limit + 1) as u64).read_to_end(&mut result)?;
    if result.len() > limit {
        return Err(io::Error::other("Media tool exceeded its output limit"));
    }
    Ok(result)
}

pub fn file_input<'a>(command: &'a mut Command, path: &Path, formats: &str) -> &'a mut Command {
    command
        .args([
            "-max_alloc",
            "268435456",
            "-max_pixels",
            "67108864",
            "-max_streams",
            "32",
            "-probesize",
            "20000000",
            "-analyzeduration",
            "5000000",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            formats,
            "-i",
        ])
        .arg(path)
}
