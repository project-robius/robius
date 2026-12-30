//! The firmware of a Mac with Apple silicon has the name of its model, e.g., "MacBook Pro (14-inch, M5 Pro)".
//! A Mac with an Intel chip only knows its code, e.g., "MacBookPro16,1".

use std::ffi::{c_char, c_int, CStr};

use super::apple::{macos_version, sysctl};
use crate::{
    names::{apple_name, tidy},
    DeviceInfo,
};

/// `io_struct_inband_t`
type Property = [u8; 4096];

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IORegistryEntryFromPath(main_port: u32, path: *const c_char) -> u32;
    fn IORegistryEntryGetProperty(entry: u32, name: *const c_char, value: *mut Property, size: *mut u32) -> c_int;
    fn IOObjectRelease(object: u32) -> c_int;
}

pub(crate) fn get() -> DeviceInfo {
    let model_code = sysctl(c"hw.model");
    let model_name = firmware_text(c"IODeviceTree:/product", c"product-name")
        .or_else(|| apple_name(model_code.as_deref()?).map(str::to_owned));
    DeviceInfo {
        model_name,
        model_code,
        manufacturer: Some("Apple".to_owned()),
        os_name: Some("macOS".to_owned()),
        os_version: macos_version(),
    }
}

/// Reads a text in the I/O Registry, which macOS fills from the firmware.
fn firmware_text(path: &CStr, name: &CStr) -> Option<String> {
    let mut text: Property = [0; 4096];
    let mut size = text.len() as u32;
    // SAFETY: the system writes at most `size` bytes to `text`, and sets `size` to how many it wrote.
    // The entry is ours to release, and 0 stands for the default port, and for an entry that doesn't exist.
    let result = unsafe {
        let entry = IORegistryEntryFromPath(0, path.as_ptr());
        if entry == 0 {
            return None;
        }
        let result = IORegistryEntryGetProperty(entry, name.as_ptr(), &mut text, &mut size);
        IOObjectRelease(entry);
        result
    };
    if result != 0 {
        return None;
    }
    tidy(&String::from_utf8_lossy(&text[..size as usize]))
}
