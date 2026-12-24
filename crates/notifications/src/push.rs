//! Pushed notifications: showing them from an Apple notification service extension, and how the
//! app presents them while it's active.

use std::{
    fmt,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
};

use crate::{show, sys, Notification, Result};

/// Runs this process as the app's notification service extension: for each pushed notification
/// the OS hands it, calls `handler` on a thread of its own. Call it from the extension binary's
/// `main`, on the main thread.
///
/// On Apple platforms it registers the principal class `RobiusNotificationService`, which the
/// extension's Info.plist must name, and hands the process to the OS, so it only returns if it
/// can't start: `Error::NoAppBundle` outside an `.appex` bundle, `Error::HandlerAlreadySet` on a
/// second call, or `Error::Platform` off the main thread or for an Info.plist that doesn't name
/// the class, the `com.apple.usernotifications.service` extension point, and on macOS the
/// `NSExtensionService_Subsystem` subsystem. Elsewhere it returns `Error::Unsupported` at once.
pub fn run_service_extension<F>(handler: F) -> Result<()>
where
    F: Fn(PushedNotification) + Send + Sync + 'static,
{
    sys::run_service_extension(Box::new(handler))
}

/// A notification pushed to the device, before the OS shows it.
///
/// Answer it with [`show`](Self::show), [`show_original`](Self::show_original) or
/// [`hide`](Self::hide). Dropping it without one of them shows the original.
pub struct PushedNotification {
    pub(crate) inner: sys::PushedInner,
}

impl PushedNotification {
    /// The push's payload as JSON: its whole APNs userInfo, `aps` included.
    pub fn payload(&self) -> &[u8] {
        self.inner.payload()
    }

    /// Sets the app's badge to `count` along with whatever this push shows (or hides), or with
    /// `None`, back to what the push itself says. A badge set with
    /// [`Notification::set_badge_count`] on what [`show`](Self::show) shows wins over it.
    pub fn set_badge(&mut self, count: Option<u32>) {
        self.inner.set_badge(count);
    }

    /// Shows `notification` instead of what was pushed, as [`Notification::show`] would show it:
    /// it takes the place of the notification showing with its id, so the app can update or
    /// cancel it by that id later. With `MessageLayout::Native`, this push becomes the notification
    /// of the first new message. A scheduled time is ignored, and an image that can't be used is
    /// left out.
    ///
    /// An invalid `notification` returns its error, and the original shows. `Ok` means it was
    /// passed on; if the OS can't show it, the original shows.
    pub fn show(self, notification: &Notification) -> Result<()> {
        self.show_all([notification])
    }

    /// Like [`show`](Self::show), but shows several notifications for this push, in this order, so
    /// the last one ends up on top. That can include what the device got no push for: while Apple
    /// can't reach a device, it only keeps the newest push of each app.
    ///
    /// Only the last one shows unless [`can_show_several`](Self::can_show_several), and with none,
    /// it's like [`hide`](Self::hide).
    pub fn show_all<'a>(
        self,
        notifications: impl IntoIterator<Item = &'a Notification>,
    ) -> Result<()> {
        let mut notifications = notifications
            .into_iter()
            .map(|notification| show::prepare_pushed(notification.options.clone()))
            .collect::<Result<Vec<_>>>()?;
        if !self.can_show_several() {
            notifications.drain(..notifications.len().saturating_sub(1));
        }
        self.inner.show(notifications)
    }

    /// Shows what was pushed, unchanged.
    pub fn show_original(self) {
        self.inner.show_original();
    }

    /// Shows nothing. If the OS insists on showing something (see [`can_hide`](Self::can_hide)),
    /// the original goes into the notification list without a banner or a sound, and is taken down
    /// again right away.
    pub fn hide(self) {
        self.inner.hide();
    }

    /// Returns whether [`hide`](Self::hide) keeps the push out of the notification list altogether:
    /// always on macOS, and on iOS with the entitlement that lets the extension filter
    /// notifications (`com.apple.developer.usernotifications.filtering`).
    pub fn can_hide(&self) -> bool {
        self.inner.can_hide()
    }

    /// Returns whether [`show_all`](Self::show_all) shows more than the last notification: always
    /// on iOS, but never on macOS, where the app can't see or remove the others.
    pub fn can_show_several(&self) -> bool {
        self.inner.can_show_several()
    }

    /// Runs `f` once if the OS is about to give up on this push (about 30 s after it came) before
    /// it was answered, on the thread the OS calls in on. Answer the push right away then: the
    /// original shows a second later. Once the OS is giving up, `f` runs at once.
    ///
    /// Otherwise, `f` is dropped right before the OS gets the answer, after everything else that
    /// [`show_all`](Self::show_all) shows. So what it holds can tell when this push is done.
    pub fn on_expiring(&self, f: impl FnOnce() + Send + 'static) {
        self.inner.on_expiring(Box::new(f));
    }
}

impl fmt::Debug for PushedNotification {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PushedNotification").finish_non_exhaustive()
    }
}

// The handler may hand it to any thread, on every platform.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PushedNotification>();
};

/// Whether pushed notifications are presented while the app is active.
static PRESENTS_PUSHED_WHILE_ACTIVE: AtomicBool = AtomicBool::new(true);

/// Whether pushed notifications (shown by the OS or an extension, not by [`Notification::show`])
/// are presented while the app is active. Default true. Apps that show their own notifications
/// from a live connection turn it off to avoid duplicates.
///
/// Turned off, a push that shows as it came (or with
/// [`show_original`](PushedNotification::show_original)) isn't presented at all while the app is
/// active, and one shown with [`PushedNotification::show`] only goes to the notification list,
/// without a banner or sound, since it may have taken the place of one the app showed. Before iOS
/// 14 and macOS 11, where only a banner puts it in the list, it shows a banner without sound. It
/// only applies on iOS and macOS, where the OS shows pushed notifications itself.
pub fn set_present_pushed_while_active(present: bool) {
    PRESENTS_PUSHED_WHILE_ACTIVE.store(present, Relaxed);
}

/// What the app last set with [`set_present_pushed_while_active`].
#[cfg_attr(not(target_vendor = "apple"), allow(dead_code))]
pub(crate) fn presents_pushed_while_active() -> bool {
    PRESENTS_PUSHED_WHILE_ACTIVE.load(Relaxed)
}
