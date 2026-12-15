//! A `BGProcessingTask` that has iOS start the app again for work it couldn't finish.
//! Info.plist has to permit it, or the work waits for the next launch.

use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    ptr::NonNull,
    sync::{Mutex, Once, OnceLock},
};

use block2::RcBlock;
use objc2::{rc::autoreleasepool, AnyThread, Message};
use objc2_background_tasks::{BGProcessingTaskRequest, BGTask, BGTaskScheduler};
use objc2_foundation::{NSArray, NSBundle, NSString};

use super::CompletionInner;
use crate::{
    completion::Completion,
    interaction::{self, Interaction, InteractionKind},
    lifetime, lock, Error, Result,
};

/// What the task's identifier adds to the bundle id.
const TASK_ID_SUFFIX: &str = ".robius-notifications.pending-work";

/// The task's identifier, once its launch handler is registered.
static TASK_ID: OnceLock<String> = OnceLock::new();
/// Makes reading the pending-work flag and asking iOS to match it one step. Nothing under it
/// may call back into the crate or take another lock.
static UPDATE: Mutex<()> = Mutex::new(());

/// Registers the task's launch handler, which iOS only takes before launch finishes.
pub(super) fn register() {
    // iOS kills an app that registers an identifier twice.
    static REGISTER: Once = Once::new();
    REGISTER.call_once(|| {
        let Some(bundle_id) = NSBundle::mainBundle().bundleIdentifier() else {
            return;
        };
        let task_id = format!("{bundle_id}{TASK_ID_SUFFIX}");
        // Registering an identifier that Info.plist doesn't list can throw.
        let is_permitted = is_in_info_plist("BGTaskSchedulerPermittedIdentifiers", &task_id)
            && is_in_info_plist("UIBackgroundModes", "processing");
        if !is_permitted {
            log_warn!(
                "Info.plist doesn't permit {task_id}, so unfinished work waits for the next launch"
            );
            return;
        }
        let launch_handler = RcBlock::new(|task: NonNull<BGTask>| {
            let task = unsafe { task.as_ref() }.retain();
            let interaction = Interaction {
                notification_id: String::new(),
                kind: InteractionKind::ResumeWork,
                metadata: Vec::new(),
                activation_token: None,
            };
            // Nothing may unwind into the OS, which calls this.
            let _ = catch_unwind(AssertUnwindSafe(|| {
                autoreleasepool(|_| {
                    let completion = Completion::new(CompletionInner::for_task(task));
                    interaction::deliver(interaction, completion);
                });
            }));
        });
        let id = NSString::from_str(&task_id);
        // A call after launch finished throws too; then the work waits for the next launch.
        let is_registered = objc2::exception::catch(AssertUnwindSafe(|| {
            // SAFETY: the identifier is listed in Info.plist, and the handler takes the one task
            // the scheduler passes, on the scheduler's own queue.
            unsafe {
                BGTaskScheduler::sharedScheduler()
                    .registerForTaskWithIdentifier_usingQueue_launchHandler(
                        &id,
                        None,
                        &launch_handler,
                    )
            }
        }));
        if matches!(is_registered, Ok(true)) {
            let _ = TASK_ID.set(task_id);
        } else {
            log_warn!("couldn't register {task_id}, so unfinished work waits for the next launch");
        }
    });
}

/// Asks iOS for a run once there's a network while the app has pending work, or drops that
/// request. Safe from any thread: whichever call runs last applies the latest value.
pub(super) fn update_request() -> Result<()> {
    let Some(task_id) = TASK_ID.get() else {
        return Ok(());
    };
    let _update = lock(&UPDATE);
    if lifetime::has_pending_work() {
        return schedule_task();
    }
    unsafe {
        BGTaskScheduler::sharedScheduler()
            .cancelTaskRequestWithIdentifier(&NSString::from_str(task_id))
    };
    Ok(())
}

/// Asks iOS to start the app again once there's a network.
fn schedule_task() -> Result<()> {
    let Some(task_id) = TASK_ID.get() else {
        return Ok(());
    };
    unsafe {
        let request = BGProcessingTaskRequest::initWithIdentifier(
            BGProcessingTaskRequest::alloc(),
            &NSString::from_str(task_id),
        );
        request.setRequiresNetworkConnectivity(true);
        BGTaskScheduler::sharedScheduler().submitTaskRequest_error(&request)
    }
    .map_err(|error| {
        Error::Platform(format!(
            "scheduling the pending-work task failed: {}",
            error.localizedDescription()
        ))
    })
}

/// Whether the Info.plist array under `key` has `value`.
fn is_in_info_plist(key: &str, value: &str) -> bool {
    NSBundle::mainBundle()
        .objectForInfoDictionaryKey(&NSString::from_str(key))
        .and_then(|list| list.downcast::<NSArray>().ok())
        .is_some_and(|list| {
            list.iter().any(|item| {
                item.downcast_ref::<NSString>()
                    .is_some_and(|item| item.to_string() == value)
            })
        })
}
