use super::{Encoder, Selector, input::detail};
use anyhow::{Result, ensure};
use std::{
    ffi::c_char,
    fs,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

unsafe extern "C" {
    fn clipp_capture_png(source: u32, owner: i32, fd: i32, error: *mut c_char) -> bool;
}

pub(crate) struct Screenshot(Selector);

impl Screenshot {
    pub fn executable(&self) -> Option<PathBuf> {
        self.0.executable()
    }
}

pub(in crate::capture) fn prepare(
    selector: Selector,
    _active: Option<&Encoder>,
) -> Result<Screenshot> {
    selector.before_capture()?;
    Ok(Screenshot(selector))
}

pub(crate) fn take(_ffmpeg: &Path, shot: Screenshot, path: &Path) -> Result<(), String> {
    save(shot.0, path).map_err(|e| format!("{e:#}"))
}

fn save(selector: Selector, path: &Path) -> Result<()> {
    // Capture at native scale, even while Replay is running at a smaller size.
    let pending = path.with_extension("capture");
    let file = fs::File::create_new(&pending)?;
    let result = (|| {
        selector.before_capture()?;
        let (source, owner) = selector.native();
        let mut error = [0; 512];
        // SAFETY: only synchronous ImageIO finalization receives this descriptor.
        ensure!(
            unsafe { clipp_capture_png(source, owner, file.as_raw_fd(), error.as_mut_ptr()) },
            "{}",
            detail(&error)
        );
        file.sync_all()?;
        selector.check()?;
        crate::storage::publish_new(&pending, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(pending);
    }
    result
}
