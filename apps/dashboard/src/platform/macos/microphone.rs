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

    pub fn error(&self) -> Option<String> {
        match unsafe { clipp_meter_level(self.0.as_ptr()) } {
            -1 => Some("Select an available microphone".into()),
            -2 => Some("Allow microphone access in System Settings → Privacy & Security".into()),
            -3 => Some("Open the installed app to request microphone access".into()),
            _ => None,
        }
    }

    pub fn level(&self) -> Option<u32> {
        match unsafe { clipp_meter_level(self.0.as_ptr()) } {
            101 => Some(0), // Waiting for permission or the first sample.
            value => value.try_into().ok(),
        }
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        unsafe { clipp_meter_close(self.0.as_ptr()) };
    }
}
