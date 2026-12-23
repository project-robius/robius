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

/// What a `PushedNotification` holds. Only Apple platforms have pushed notifications to show, so
/// elsewhere there's never one.
#[cfg(not(target_vendor = "apple"))]
pub(crate) enum PushedInner {}

#[cfg(not(target_vendor = "apple"))]
impl PushedInner {
    pub(crate) fn payload(&self) -> &[u8] {
        match *self {}
    }

    pub(crate) fn set_badge(&mut self, _count: Option<u32>) {
        match *self {}
    }

    pub(crate) fn show(
        self,
        _notifications: Vec<crate::notification::NotificationOptions>,
    ) -> Result<()> {
        match self {}
    }

    pub(crate) fn show_original(self) {
        match self {}
    }

    pub(crate) fn hide(self) {
        match self {}
    }

    pub(crate) fn can_hide(&self) -> bool {
        match *self {}
    }

    pub(crate) fn can_show_several(&self) -> bool {
        match *self {}
    }

    pub(crate) fn on_expiring(&self, _f: Box<dyn FnOnce() + Send>) {
        match *self {}
    }
}

/// Runs the process as a notification service extension, which only Apple platforms have.
#[cfg(not(target_vendor = "apple"))]
pub(crate) fn run_service_extension(
    _handler: Box<dyn Fn(crate::PushedNotification) + Send + Sync>,
) -> Result<()> {
    Err(Error::Unsupported)
}

/// Whether the process still waits to hear why the OS started it, so it can't end through the idle
/// handler yet. Once it stops waiting, the backend queues an idle check. Only the Apple backend
/// waits, on macOS until launch finishes.
#[cfg(not(target_vendor = "apple"))]
pub(crate) fn is_launch_pending() -> bool {
    false
}

/// Fails on a message's picture that can be read but that the platform can't show. Only the Apple
/// and Windows backends have a check of their own.
#[cfg(not(any(target_vendor = "apple", target_os = "windows")))]
pub(crate) fn check_message_image(_image: &std::path::Path) -> Result<()> {
    Ok(())
}
