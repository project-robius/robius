//! Whether macOS launched the app for a notification button or reply, known once launch finishes.
//!
//! Makepad reads the same signal to keep such a launch windowless, so the two always agree.

use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    ptr::NonNull,
    sync::{Mutex, Once},
};

use block2::RcBlock;
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_app_kit::{
    NSApplicationDidFinishLaunchingNotification, NSApplicationLaunchUserNotificationKey,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol};
use objc2_user_notifications::{UNNotificationDefaultActionIdentifier, UNNotificationResponse};

use crate::{
    identity::{self, Launch},
    lock,
};

/// The observer `observe_launch` added, until launch finishes.
static OBSERVER: Mutex<Option<Observer>> = Mutex::new(None);

/// Watches for the end of launch, once per process.
pub(super) fn observe_launch() {
    static OBSERVE: Once = Once::new();
    OBSERVE.call_once(|| {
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
    });
}

struct Observer(Retained<ProtocolObject<dyn NSObjectProtocol>>);
// SAFETY: the token only ever goes back to the notification center, which any thread may use.
unsafe impl Send for Observer {}
