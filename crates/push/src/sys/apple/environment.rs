//! Which APNs environment the app's tokens are for. A token only works with the servers of the
//! environment it came from, so the app server has to know it. It's the `aps-environment` that
//! the app is signed with, which its provisioning profile has to grant, so the profile says it.

use std::path::Path;

use objc2::rc::autoreleasepool;
use objc2_foundation::NSBundle;

use crate::state::SavedApnsEnvironment;

/// The profile's entitlement keys: iOS's, then macOS's (Mac Catalyst apps have the latter too).
const KEYS: [&[u8]; 2] = [
    b"<key>aps-environment</key>",
    b"<key>com.apple.developer.aps-environment</key>",
];

/// The environment of the app's tokens: the sandbox for the simulator and for development
/// profiles, production for distribution profiles and for apps without a profile (the App
/// Store and TestFlight strip it).
pub(super) fn get() -> SavedApnsEnvironment {
    if is_simulator() {
        return SavedApnsEnvironment::Development;
    }
    let profile = autoreleasepool(|_| {
        let bundle = NSBundle::mainBundle().bundlePath().to_string();
        let bundle = Path::new(&bundle);
        // iOS's place, then macOS's (and Mac Catalyst's).
        [
            bundle.join("embedded.mobileprovision"),
            bundle.join("Contents").join("embedded.provisionprofile"),
        ]
        .iter()
        .find_map(|path| std::fs::read(path).ok())
    });
    match profile.as_deref().and_then(find_aps_environment) {
        Some(b"development") => SavedApnsEnvironment::Development,
        _ => SavedApnsEnvironment::Production,
    }
}

/// Whether the app runs in the iOS simulator, whose tokens are for the sandbox.
fn is_simulator() -> bool {
    // The simulator sets this for every process it runs.
    cfg!(target_os = "ios") && std::env::var_os("SIMULATOR_UDID").is_some()
}

/// The `aps-environment` value in a provisioning profile: a signed message whose content is an
/// XML property list, which the search reads as is.
fn find_aps_environment(profile: &[u8]) -> Option<&[u8]> {
    KEYS.iter().find_map(|key| {
        let after_key = &profile[find(profile, key)? + key.len()..];
        let start = after_key
            .iter()
            .position(|byte| !byte.is_ascii_whitespace())?;
        let value = after_key[start..].strip_prefix(b"<string>")?;
        Some(&value[..find(value, b"</string>")?])
    })
}

/// Where `needle` first appears in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
