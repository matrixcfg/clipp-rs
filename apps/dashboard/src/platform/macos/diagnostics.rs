use std::fmt::Write;

unsafe extern "C" {
    fn clipp_macos_version(version: *mut i32);
}

pub(crate) fn append_to(report: &mut String) {
    let mut version = [0; 3];
    unsafe { clipp_macos_version(version.as_mut_ptr()) };
    let [major, minor, patch] = version;
    let arch = std::env::consts::ARCH;
    let _ = writeln!(report, "macOS {major}.{minor}.{patch} · {arch}");
}
