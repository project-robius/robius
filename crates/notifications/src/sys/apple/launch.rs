//! Whether macOS launched the app for a notification button or reply, known once launch finishes.
//!
//! Makepad reads the same signal to keep such a launch windowless, so the two always agree.

use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    ptr::NonNull,
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        Mutex, Once,
    },
    time::Duration,
};

use block2::RcBlock;
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_app_kit::{
    NSApplicationDidFinishLaunchingNotification, NSApplicationLaunchUserNotificationKey,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol};
use objc2_user_notifications::{UNNotificationDefaultActionIdentifier, UNNotificationResponse};

use crate::{
    dispatch,
    identity::{self, Launch},
    lifetime, lock,
};

/// How long the process waits for launch to finish before it may end without knowing why macOS
/// started it. Launch finishes once the app's run loop runs, and an observer added after that
/// never hears of it.
const LAUNCH_WAIT: Duration = Duration::from_secs(60);

/// The observer `observe_launch` added, until launch finishes.
static OBSERVER: Mutex<Option<Observer>> = Mutex::new(None);
/// Set from just before the observer is added until launch finishes or `LAUNCH_WAIT` passes.
static IS_WAITING: AtomicBool = AtomicBool::new(false);

/// Whether the process waits for launch to finish, which says whether it's for a button or reply.
/// Until then such a launch looks normal, so it can't end through the idle handler yet.
pub(crate) fn is_launch_pending() -> bool {
    IS_WAITING.load(SeqCst)
}

/// Watches for the end of launch, once per process.
pub(super) fn observe_launch() {
    static OBSERVE: Once = Once::new();
    OBSERVE.call_once(|| {
        // Only an app bundle gets notifications, so only its launch can be for one.
        let can_be_for_notification = super::get_unavailable_error().is_none();
        if can_be_for_notification {
            // Before the observer, so a launch that finishes right away can't leave it set.
            IS_WAITING.store(true, SeqCst);
            lifetime::note_needed();
        }
        let on_launch_finished = RcBlock::new(|notification: NonNull<NSNotification>| {
            // Nothing may unwind into AppKit, which calls this.
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let (key, default_action_id) = unsafe {
                    (
                        NSApplicationLaunchUserNotificationKey,
                        UNNotificationDefaultActionIdentifier,
                    )
                };
                let value = unsafe { notification.as_ref() }
                    .userInfo()
                    .and_then(|info| info.objectForKey(key));
                // AppKit documents an NSUserNotification here, but in practice an app on UN gets
                // a UNNotificationResponse. Anything else deliberately means a normal launch.
                let response = value
                    .as_deref()
                    .and_then(|value| value.downcast_ref::<UNNotificationResponse>());
                if value.is_some() && response.is_none() {
                    log_warn!(
                        "the launch's notification isn't a UNNotificationResponse, so the launch \
                         counts as a normal one"
                    );
                }
                // A response to a button or reply, rather than to a tap on the notification itself.
                let is_action_launch = response
                    .is_some_and(|response| *response.actionIdentifier() != *default_action_id);
                if is_action_launch {
                    identity::set_launch(Launch::Notification);
                }
                let observer = lock(&OBSERVER).take();
                if let Some(observer) = observer {
                    let observer: &ProtocolObject<dyn NSObjectProtocol> = &observer.0;
                    // SAFETY: this is the observer `observe_launch` added.
                    unsafe {
                        NSNotificationCenter::defaultCenter().removeObserver(observer.as_ref())
                    };
                }
                // Only now that the launch is known, so an idle check can't take one for a
                // button or reply as normal.
                stop_waiting();
            }));
        });
        // SAFETY: the name is AppKit's, and with no queue the block runs right where AppKit
        // posts it, on the main thread.
        let observer = unsafe {
            NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                Some(NSApplicationDidFinishLaunchingNotification),
                None,
                None,
                &on_launch_finished,
            )
        };
        *lock(&OBSERVER) = Some(Observer(observer));
        if can_be_for_notification {
            dispatch::submit_after(LAUNCH_WAIT, stop_waiting);
        }
    });
}

/// Lets the process end through the idle handler once nothing needs it.
fn stop_waiting() {
    if IS_WAITING.swap(false, SeqCst) {
        lifetime::queue_idle_check();
    }
}

struct Observer(Retained<ProtocolObject<dyn NSObjectProtocol>>);
// SAFETY: the token only ever goes back to the notification center, which any thread may use.
unsafe impl Send for Observer {}
