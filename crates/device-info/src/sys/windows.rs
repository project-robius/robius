//! Windows keeps what a PC's firmware says about the model in the registry.

use std::{
    ffi::c_void,
    mem::{size_of, size_of_val, zeroed},
    ptr,
};

use crate::{pc, DeviceInfo};

/// `OSVERSIONINFOW`
#[repr(C)]
struct VersionInfo {
    size: u32,
    major: u32,
    minor: u32,
    build: u32,
    platform: u32,
    service_pack: [u16; 128],
}

/// `0x8000_0002` as a `LONG`, sign-extended to the size of a pointer.
const HKEY_LOCAL_MACHINE: *mut c_void = 0x8000_0002_u32 as i32 as isize as *mut c_void;
const RRF_RT_REG_SZ: u32 = 0x0002;

#[link(name = "advapi32")]
extern "system" {
    fn RegGetValueW(
        key: *mut c_void,
        sub_key: *const u16,
        value: *const u16,
        flags: u32,
        kind: *mut u32,
        data: *mut c_void,
        size: *mut u32,
    ) -> i32;
}

#[link(name = "ntdll")]
extern "system" {
    fn RtlGetVersion(info: *mut VersionInfo) -> i32;
}

pub(crate) fn get() -> DeviceInfo {
    DeviceInfo {
        os_name: Some("Windows".to_owned()),
        os_version: Some(version()),
        ..pc::describe(
            ["SystemManufacturer", "SystemProductName", "SystemVersion", "SystemFamily"].map(firmware_text),
        )
    }
}

fn firmware_text(name: &str) -> Option<String> {
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<_>>();
    let mut text = [0_u16; 512];
    let mut size = size_of_val(&text) as u32;
    // SAFETY: both names end with a null character. The system writes at most `size` bytes to `text`,
    // and sets `size` to how many it wrote.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            wide(r"HARDWARE\DESCRIPTION\System\BIOS").as_ptr(),
            wide(name).as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            text.as_mut_ptr().cast(),
            &mut size,
        )
    };
    (status == 0).then(|| String::from_utf16_lossy(&text[..size as usize / size_of::<u16>()]))
}

/// Returns the version that people know this Windows by. The system function for that, `GetVersionExW`,
/// says that it's Windows 8, unless the app's manifest lists the newer versions.
fn version() -> String {
    // SAFETY: a `VersionInfo` is made of plain numbers, and `size` tells the system how much it can write.
    // This function can't fail.
    let info = unsafe {
        let mut info: VersionInfo = zeroed();
        info.size = size_of::<VersionInfo>() as u32;
        RtlGetVersion(&mut info);
        info
    };
    match (info.major, info.minor, info.build) {
        (10, 0, 22000..) => "11".to_owned(),
        (10, 0, _) => "10".to_owned(),
        (6, 3, _) => "8.1".to_owned(),
        (6, 2, _) => "8".to_owned(),
        (6, 1, _) => "7".to_owned(),
        (major, minor, _) => format!("{major}.{minor}"),
    }
}
