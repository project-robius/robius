//! iOS and macOS, where the OS passes URLs to the running app itself: as Apple events on macOS,
//! and to the app or scene delegate on iOS. Universal links come to the delegate on both.

mod hooks;
#[cfg(target_os = "ios")]
mod ios;
#[cfg(target_os = "macos")]
mod macos;

use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2_foundation::{ns_string, NSUserActivity, NSURL};

#[cfg(target_os = "ios")]
use ios as platform;
#[cfg(target_os = "macos")]
use macos as platform;

use crate::{catch_panic, delivery, AppUrls, Launch, OpenedUrl, Result};

pub(crate) fn register(_: &AppUrls) -> Result<Launch> {
    on_main(platform::install);
    Ok(Launch::Normal)
}

pub(crate) fn opens_this_app(scheme: &str) -> Result<bool> {
    platform::opens_this_app(scheme)
}

/// The OS keeps a single instance itself.
pub(crate) fn on_app_exit() {}

/// Passes `url` to the app, if there is one and it isn't a file, which the app's own delegate
/// opens as a document. Returns whether it did.
fn deliver_url(url: Option<&NSURL>) -> bool {
    let Some(url) = url.filter(|url| !url.isFileURL()) else {
        return false;
    };
    let Some(url) = url.absoluteString() else {
        return false;
    };
    delivery::deliver(OpenedUrl::new(url.to_string()));
    true
}

/// Passes the URL of `activity` to the app if it's a universal link (or Handoff from a browser on
/// one of the app's associated domains). Returns whether it was.
fn deliver_user_activity(activity: Option<&NSUserActivity>) -> bool {
    let Some(activity) = activity else {
        return false;
    };
    // `NSUserActivityTypeBrowsingWeb`, by value, as the constant isn't in every OS version's
    // Foundation that Rust supports.
    if !activity
        .activityType()
        .isEqualToString(ns_string!("NSUserActivityTypeBrowsingWeb"))
    {
        return false;
    }
    deliver_url(activity.webpageURL().as_deref())
}

/// Runs `job` on the main thread: right away if this is it, else once the main queue gets to it.
fn on_main(job: impl FnOnce() + Send + 'static) {
    let job = move || {
        if catch_panic(job).is_none() {
            log_error!("robius-url-handler's work on the main thread panicked");
        }
    };
    if MainThreadMarker::new().is_some() {
        job();
    } else {
        DispatchQueue::main().exec_async(job);
    }
}
