//! What macOS and iOS have in common.

use std::{
    ffi::{c_char, c_int, c_void, CStr},
    fs, ptr,
};

use crate::names::tidy;

extern "C" {
    fn sysctlbyname(
        name: *const c_char,
        old: *mut c_void,
        old_size: *mut usize,
        new: *mut c_void,
        new_size: usize,
    ) -> c_int;
}

/// Reads one of the system's values, if it's a text.
pub(super) fn sysctl(name: &CStr) -> Option<String> {
    let mut text = [0_u8; 128];
    let mut size = text.len();
    // SAFETY: the system writes at most `size` bytes to `text`, and sets `size` to how many it wrote.
    let result = unsafe {
        sysctlbyname(name.as_ptr(), text.as_mut_ptr().cast(), &mut size, ptr::null_mut(), 0)
    };
    if result != 0 {
        return None;
    }
    tidy(&String::from_utf8_lossy(&text[..size]))
}

/// Returns the version of macOS.
///
/// The system functions for this can be wrong: they tell an app that was built with an old SDK
/// that macOS 26 is macOS 16.
pub(super) fn macos_version() -> Option<String> {
    // Such an app also gets another file instead of the second one, so macOS 11 added the first one.
    const PATHS: [&str; 2] = [
        "/System/Library/CoreServices/.SystemVersionPlatform.plist",
        "/System/Library/CoreServices/SystemVersion.plist",
    ];
    PATHS.into_iter().find_map(|path| {
        let file = fs::read_to_string(path).ok()?;
        let (_, value) = file.split_once("<key>ProductVersion</key>")?;
        let (_, value) = value.split_once("<string>")?;
        tidy(value.split_once("</string>")?.0)
    })
}
