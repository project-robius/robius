//! Picks this platform's backend. Every backend has the items `unsupported.rs` documents,
//! with the same signatures and meanings.

use crate::{Error, Result};

cfg_if::cfg_if! {
    if #[cfg(target_os = "android")] {
        mod android;
        pub(crate) use android::*;
    } else if #[cfg(target_vendor = "apple")] {
        mod apple;
        pub(crate) use apple::*;
    } else if #[cfg(target_os = "windows")] {
        mod windows;
        pub(crate) use windows::*;
    } else if #[cfg(all(target_os = "linux", not(target_env = "ohos")))] {
        mod linux;
        pub(crate) use linux::*;
    } else {
        mod unsupported;
        pub(crate) use unsupported::*;
    }
}

/// Who shows a notification at its `scheduled_time`.
// Each backend uses just one of these.
#[allow(dead_code)]
pub(crate) enum Scheduling {
    /// The OS, even after the app exits.
    Os,
    /// The crate's own scheduler, while the process runs.
    InProcess,
    /// Nobody.
    Unsupported,
}

/// Fails at once where notifications can't work, without asking the OS.
pub(crate) fn ensure_available() -> Result<()> {
    if !SUPPORTED {
        return Err(Error::Unsupported);
    }
    get_unavailable_error().map_or(Ok(()), Err)
}

/// `show`, for a backend whose `show` returns the OS's answer itself. Android's posts wait in a
/// queue, so its own `show_then` takes `on_shown` once the post is queued and answers it later,
/// leaving it for the caller only if the show failed before that.
#[cfg(not(target_os = "android"))]
pub(crate) fn show_then(
    options: &crate::notification::NotificationOptions,
    _on_shown: &mut Option<crate::callback::Callback<()>>,
) -> Result<()> {
    show(options)
}

/// Fails on a message's picture that can be read but that the platform can't show. Only the Apple
/// and Windows backends have a check of their own.
#[cfg(not(any(target_vendor = "apple", target_os = "windows")))]
pub(crate) fn check_message_image(_image: &std::path::Path) -> Result<()> {
    Ok(())
}
