//! iOS only tells apps the code of a model, e.g., "iPhone18,1". But the system's list of file types also has
//! a type for each of Apple's devices, by its code, and the description of that type is the model's name.
//! An iOS update adds the newest devices to that list.

use std::{env, ptr};

use objc2::{rc::Retained, runtime::NSObjectProtocol, sel};
use objc2_foundation::{ns_string, NSProcessInfo, NSString};

use super::apple::{macos_version, sysctl};
use crate::{
    names::{apple_name, tidy},
    DeviceInfo,
};

// Every version of iOS has these. Their replacement, the `UTType` class, needs iOS 14.
#[link(name = "MobileCoreServices", kind = "framework")]
extern "C" {
    fn UTTypeCreatePreferredIdentifierForTag(
        tag_class: *const NSString,
        tag: *const NSString,
        conforming_to: *const NSString,
    ) -> *mut NSString;
    fn UTTypeCopyDescription(identifier: *const NSString) -> *mut NSString;
}

pub(crate) fn get() -> DeviceInfo {
    let process = NSProcessInfo::processInfo();
    // Macs can run iOS apps, too, which iOS 13 and later can tell.
    let is_on_mac = process.respondsToSelector(sel!(isMacCatalystApp)) && process.isMacCatalystApp();
    let model_code = if is_on_mac {
        sysctl(c"hw.model")
    } else {
        // In the simulator, the system's own value is the Mac's.
        env::var("SIMULATOR_MODEL_IDENTIFIER").ok().or_else(|| sysctl(c"hw.machine"))
    };
    let model_name = model_code.as_deref().and_then(|code| match code {
        // iOS 27.2 only describes this one as an "iPhone".
        "iPhone19,4" => Some("iPhone Duo".to_owned()),
        _ => type_name(code).or_else(|| apple_name(code).map(str::to_owned)),
    });
    let version = process.operatingSystemVersion();
    let (os_name, os_version) = if is_on_mac {
        ("macOS", macos_version())
    } else {
        let is_ipad = model_code.as_deref().is_some_and(|code| code.starts_with("iPad"));
        let patch = if version.patchVersion == 0 { String::new() } else { format!(".{}", version.patchVersion) };
        (
            if is_ipad && version.majorVersion >= 13 { "iPadOS" } else { "iOS" },
            Some(format!("{}.{}{patch}", version.majorVersion, version.minorVersion)),
        )
    };
    DeviceInfo {
        model_name,
        model_code,
        manufacturer: Some("Apple".to_owned()),
        os_name: Some(os_name.to_owned()),
        os_version,
    }
}

/// Returns how the system describes the type of a device with this code, e.g., "iPhone 17 Pro" for "iPhone18,1".
fn type_name(code: &str) -> Option<String> {
    let tag_class = ns_string!("com.apple.device-model-code");
    // SAFETY: all of these are strings, or null. Both functions return a new string that's ours to release, or null.
    let description = unsafe {
        let tag = NSString::from_str(code);
        let identifier = Retained::from_raw(UTTypeCreatePreferredIdentifierForTag(tag_class, &*tag, ptr::null()))?;
        Retained::from_raw(UTTypeCopyDescription(&*identifier))?
    };
    // Older ones list their model numbers, too, e.g., "iPhone X (Model A1865, A1901, A1902, A1903)".
    tidy(description.to_string().split(" (Model ").next()?)
}
