use anyhow::{Context, Result};
use std::{
    ffi::{CString, c_char, c_void},
    ptr::NonNull,
};

unsafe extern "C" {
    fn clipp_meter_open(id: *const c_char) -> *mut c_void;
    fn clipp_meter_level(handle: *mut c_void) -> i32;
    fn clipp_meter_close(handle: *mut c_void);
}

pub(crate) struct Meter(NonNull<c_void>);

impl Meter {
    pub fn open(id: &str) -> Result<Self> {
        let name = CString::new(id)?;
        NonNull::new(unsafe { clipp_meter_open(name.as_ptr()) })
            .map(Self)
            .context("Could not start the microphone test")
    }

    pub fn poll(&self) -> Result<Option<u32>, String> {
        poll_level(|| unsafe { clipp_meter_level(self.0.as_ptr()) })
    }
}

// Permission can change between native reads. Decode one snapshot per tick.
fn poll_level(read: impl FnOnce() -> i32) -> Result<Option<u32>, String> {
    match read() {
        -1 => Err("Select an available microphone".into()),
        -2 => Err("Allow microphone access in System Settings → Privacy & Security".into()),
        -3 => Err("Open the installed app to request microphone access".into()),
        101 => Ok(Some(0)), // Waiting for permission or the first sample.
        value => Ok(value.try_into().ok()),
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        unsafe { clipp_meter_close(self.0.as_ptr()) };
    }
}

#[test]
fn pending_microphone_permission_can_be_denied_between_polls() {
    let mut levels = [101, -2].into_iter();
    let mut next = || levels.next().unwrap();
    assert_eq!(poll_level(&mut next), Ok(Some(0)));
    assert_eq!(
        poll_level(next).unwrap_err(),
        "Allow microphone access in System Settings → Privacy & Security"
    );
    assert_eq!(poll_level(|| 74), Ok(Some(74)));
    assert_eq!(poll_level(|| -4), Ok(None));
}
