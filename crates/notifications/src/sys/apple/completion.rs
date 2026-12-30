//! What an Apple `Completion` holds until the app is done: UN's completion handler, on iOS some
//! background time or the pending-work task, and the unfinished notice. The app's own work only
//! has the background time and the notice.

use std::sync::{Arc, Mutex};
#[cfg(target_os = "ios")]
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, Ordering},
        Weak,
    },
    time::{Duration, Instant},
};

use block2::{DynBlock, RcBlock};
use dispatch2::DispatchQueue;
#[cfg(target_os = "ios")]
use dispatch2::{DispatchQoS, DispatchTime, GlobalQueueIdentifier};
#[cfg(target_os = "ios")]
use objc2::rc::Retained;
use objc2::{rc::autoreleasepool, MainThreadMarker};
#[cfg(target_os = "ios")]
use objc2_background_tasks::BGTask;
#[cfg(target_os = "ios")]
use objc2_foundation::{ns_string, NSString};
#[cfg(target_os = "ios")]
use objc2_ui_kit::{UIBackgroundTaskIdentifier, UIBackgroundTaskInvalid};
#[cfg(target_os = "ios")]
use objc2_user_notifications::{UNNotificationRequest, UNTimeIntervalNotificationTrigger};

#[cfg(target_os = "ios")]
use crate::{dispatch, lazy_thread::run_caught, split};
use crate::{interaction::InteractionKind, lock, notification::NotificationOptions};

/// How long after iOS stops the app its unfinished notice shows.
#[cfg(target_os = "ios")]
const NOTICE_DELAY: Duration = Duration::from_secs(10);
/// How often work that's still running pushes its notice back.
#[cfg(target_os = "ios")]
const NOTICE_PUSH_BACK_INTERVAL: Duration = Duration::from_secs(5);
/// The most an expiration handler waits on UN, since iOS kills an app whose handler takes a few
/// seconds, and the app's own callbacks may need most of them.
#[cfg(target_os = "ios")]
const EXPIRY_WAIT_BUDGET: Duration = Duration::from_millis(500);

/// Asks iOS for background time to finish the app's own work, which macOS apps don't need.
pub(crate) fn begin_work() -> CompletionInner {
    let inner = CompletionInner::default();
    autoreleasepool(|_| inner.begin_background_task());
    inner
}

/// What a `Completion` holds here; dropping it releases the hold.
#[derive(Default)]
pub(crate) struct CompletionInner {
    state: Arc<Mutex<State>>,
}

/// Shared with the expiration handlers and the notice's push-backs.
#[derive(Default)]
struct State {
    response_handler: Option<ResponseHandler>,
    #[cfg(target_os = "ios")]
    background_task: Option<UIBackgroundTaskIdentifier>,
    #[cfg(target_os = "ios")]
    pending_work_task: Option<PendingWorkTask>,
    /// Its calls to UN are all made under the lock, so a wait after locking covers them.
    #[cfg(target_os = "ios")]
    notice: Option<Notice>,
    /// Counts the notices set, so a replaced notice's push-backs stop.
    #[cfg(target_os = "ios")]
    notice_count: u64,
    /// What runs once iOS takes the time back.
    #[cfg(target_os = "ios")]
    on_expiring: Vec<Box<dyn FnOnce() + Send>>,
    /// The app dropped its `Completion`, so the notice mustn't show any more.
    #[cfg(target_os = "ios")]
    is_notice_stopped: bool,
    /// iOS took the time back before the app was done.
    #[cfg(target_os = "ios")]
    is_expired: bool,
    is_finished: bool,
}

impl CompletionInner {
    /// Holds UN's handler for a response, plus some background time on iOS for buttons and replies.
    pub(super) fn for_response(handler: &DynBlock<dyn Fn()>, kind: &InteractionKind) -> Self {
        let inner = Self::default();
        lock(&inner.state).response_handler = Some(ResponseHandler(handler.copy()));
        if matches!(
            kind,
            InteractionKind::Reply { .. } | InteractionKind::Action { .. }
        ) {
            inner.begin_background_task();
        }
        inner
    }

    // Desktop apps aren't suspended, so there's no time to ask for.
    #[cfg(not(target_os = "ios"))]
    fn begin_background_task(&self) {}

    #[cfg(not(target_os = "ios"))]
    pub(crate) fn has_expired(&self) -> bool {
        false
    }

    #[cfg(not(target_os = "ios"))]
    pub(crate) fn on_expiring(&self, _f: Box<dyn FnOnce() + Send>) {}

    // Desktop apps keep running, so the notice never shows.
    #[cfg(not(target_os = "ios"))]
    pub(crate) fn set_unfinished_notice(&self, _notice: NotificationOptions) {}

    #[cfg(not(target_os = "ios"))]
    pub(crate) fn clear_unfinished_notice(&self) {}

    #[cfg(not(target_os = "ios"))]
    pub(crate) fn stop_unfinished_notice(&self) {}
}

impl Drop for CompletionInner {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            if !finish_work(&self.state) {
                return;
            }
            if MainThreadMarker::new().is_some() {
                end_hold(&self.state);
                return;
            }
            // Still pending until UN's handler has run, so an idle launch can't end before it.
            crate::completion::add_pending();
            let state = Arc::clone(&self.state);
            DispatchQueue::main().exec_async(move || {
                end_hold(&state);
                crate::completion::remove_pending();
            });
        });
    }
}

/// Marks the work as done; false if it already was.
#[cfg(not(target_os = "ios"))]
fn finish_work(state: &Mutex<State>) -> bool {
    !std::mem::replace(&mut lock(state).is_finished, true)
}

/// Marks the work as done, unless iOS already took the time back; false if it did.
///
/// A notice that hasn't shown is gone before this returns, so it can't fire once iOS suspends us.
#[cfg(target_os = "ios")]
fn finish_work(state: &Mutex<State>) -> bool {
    let (was_notice_set, has_task) = {
        let mut guard = lock(state);
        if guard.is_finished {
            return false;
        }
        guard.is_finished = true;
        if let (Some(notice), Ok(center)) = (guard.notice.take(), super::get_notification_center())
        {
            center.removePendingNotificationRequestsWithIdentifiers(&super::build_id_list([
                &notice.id,
            ]));
        }
        (guard.notice_count > 0, guard.pending_work_task.is_some())
    };
    // `clear_unfinished_notice` doesn't wait for its removal to reach UN, so this waits for it too.
    if was_notice_set {
        if let Ok(center) = super::get_notification_center() {
            super::wait_until_sent(center);
        }
    }
    if has_task {
        update_pending_work_request();
    }
    true
}

/// Gives the OS its time back: calls UN's handler, then ends whatever time iOS gave.
fn end_hold(state: &Mutex<State>) {
    let mut guard = lock(state);
    let handler = guard.response_handler.take();
    #[cfg(target_os = "ios")]
    let (background_task, pending_work_task, is_expired) = (
        guard.background_task.take(),
        guard.pending_work_task.take(),
        guard.is_expired,
    );
    drop(guard);
    if let Some(handler) = handler {
        handler.0.call(());
    }
    #[cfg(target_os = "ios")]
    {
        if let Some(id) = background_task {
            if let Some(app) = super::get_shared_application() {
                app.endBackgroundTask(id);
            }
        }
        if let Some(task) = pending_work_task {
            // SAFETY: a task may be completed from any thread.
            unsafe { task.0.setTaskCompletedWithSuccess(!is_expired) };
        }
    }
}

/// UN's completion handler for a response.
struct ResponseHandler(RcBlock<dyn Fn()>);
// SAFETY: UN's handler may be called and released on any thread.
unsafe impl Send for ResponseHandler {}

#[cfg(target_os = "ios")]
impl CompletionInner {
    /// Holds a pending-work task until the app is done, or until iOS stops it.
    pub(super) fn for_task(task: Retained<BGTask>) -> Self {
        let inner = Self::default();
        lock(&inner.state).pending_work_task = Some(PendingWorkTask(task.clone()));
        let state = Arc::clone(&inner.state);
        let on_expiry = RcBlock::new(move || expire(&state));
        // SAFETY: the task calls the block at most once, then lets it go.
        unsafe { task.setExpirationHandler(Some(&on_expiry)) };
        inner
    }

    pub(crate) fn has_expired(&self) -> bool {
        lock(&self.state).is_expired
    }

    pub(crate) fn on_expiring(&self, f: Box<dyn FnOnce() + Send>) {
        let mut state = lock(&self.state);
        if state.is_expired {
            drop(state);
            run_caught(f);
        } else {
            state.on_expiring.push(f);
        }
    }

    /// Asks iOS for time to finish, since it suspends the app as soon as UN's handler runs, or a
    /// few seconds after the user leaves it.
    fn begin_background_task(&self) {
        let Some(app) = super::get_shared_application() else {
            return;
        };
        let state = Arc::clone(&self.state);
        let on_expiry = RcBlock::new(move || expire(&state));
        // UN may call the delegate off the main thread, and so may the app, and Apple documents
        // `beginBackgroundTaskWithName:expirationHandler:` and `endBackgroundTask:` as safe to
        // call from a non-main thread. They're all that `app` gets here, since the rest of it is
        // main-thread-only.
        let id = app.beginBackgroundTaskWithName_expirationHandler(
            Some(ns_string!("robius-notifications")),
            Some(&on_expiry),
        );
        if id == unsafe { UIBackgroundTaskInvalid } {
            // iOS has no more time to give, except for as long as it waits for UN's handler.
            let mut state = lock(&self.state);
            state.is_expired = state.response_handler.is_none();
            return;
        }
        let mut state = lock(&self.state);
        if state.is_finished {
            // iOS took the time back while we asked for it.
            drop(state);
            app.endBackgroundTask(id);
        } else {
            state.background_task = Some(id);
        }
    }

    /// On the OS thread: shows `notice` about 10 s after iOS stops the app before this drops.
    pub(crate) fn set_unfinished_notice(&self, notice: NotificationOptions) {
        autoreleasepool(|_| {
            let Ok(center) = super::get_notification_center() else {
                return;
            };
            // Without the image, since UN takes an image's file away at the first add.
            let content = super::build_content(center, &notice, false, None);
            // Logged only once, since every notice with an image goes without it.
            static HAS_WARNED: AtomicBool = AtomicBool::new(false);
            if notice.display_image().is_some() && !HAS_WARNED.swap(true, Ordering::Relaxed) {
                log_warn!("an iOS unfinished notice shows without its image");
            }
            let id = NSString::from_str(&notice.id);
            let trigger = UNTimeIntervalNotificationTrigger::triggerWithTimeInterval_repeats(
                NOTICE_DELAY.as_secs_f64(),
                false,
            );
            let notice = Notice {
                id: notice.id,
                later: UNNotificationRequest::requestWithIdentifier_content_trigger(
                    &id,
                    &content,
                    Some(&trigger),
                ),
                now: UNNotificationRequest::requestWithIdentifier_content_trigger(
                    &id, &content, None,
                ),
            };
            let count = {
                let mut state = lock(&self.state);
                if state.is_finished || state.is_notice_stopped {
                    return;
                }
                if let Some(earlier) = state
                    .notice
                    .take()
                    .filter(|earlier| earlier.id != notice.id)
                {
                    center.removePendingNotificationRequestsWithIdentifiers(&super::build_id_list(
                        [&earlier.id],
                    ));
                }
                center.addNotificationRequest_withCompletionHandler(&notice.later, None);
                state.notice = Some(notice);
                state.notice_count += 1;
                state.notice_count
            };
            push_back_notice_later(Arc::downgrade(&self.state), count);
        });
    }

    pub(crate) fn clear_unfinished_notice(&self) {
        autoreleasepool(|_| {
            let mut state = lock(&self.state);
            let Some(notice) = state.notice.take() else {
                return;
            };
            if let Ok(center) = super::get_notification_center() {
                center.removePendingNotificationRequestsWithIdentifiers(&super::build_id_list([
                    &notice.id,
                ]));
            }
        });
    }

    /// On the thread that drops the `Completion`: takes the notice back for good without waiting,
    /// while the hold itself still waits for the app's earlier calls.
    pub(crate) fn stop_unfinished_notice(&self) {
        lock(&self.state).is_notice_stopped = true;
        self.clear_unfinished_notice();
    }
}

/// Adding the notice again pushes its trigger back, so it only fires once iOS stops the app.
// Off the OS thread, so a slow job there can't hold a push-back up until the notice fires.
#[cfg(target_os = "ios")]
fn push_back_notice_later(state: Weak<Mutex<State>>, count: u64) {
    let Ok(when) = DispatchTime::try_from(NOTICE_PUSH_BACK_INTERVAL) else {
        return;
    };
    let queue = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
        DispatchQoS::Default,
    ));
    let _ = queue.after(when, move || {
        let Some(shared) = state.upgrade() else {
            return;
        };
        let is_pushed_back = autoreleasepool(|_| {
            let guard = lock(&shared);
            let is_current = !guard.is_finished && guard.notice_count == count;
            let (Some(notice), Ok(center)) = (
                guard.notice.as_ref().filter(|_| is_current),
                super::get_notification_center(),
            ) else {
                return false;
            };
            center.addNotificationRequest_withCompletionHandler(&notice.later, None);
            true
        });
        if is_pushed_back {
            push_back_notice_later(state, count);
        }
    });
}

/// iOS takes the time back: shows the notice now, and lets the OS go before this returns.
#[cfg(target_os = "ios")]
fn expire(state: &Mutex<State>) {
    // Nothing may unwind into the OS, which calls this.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        autoreleasepool(|_| {
            // One budget for every wait on UN below, so a stalled UN can't hold the handler up.
            let deadline = Instant::now() + EXPIRY_WAIT_BUDGET;
            // The hold ends last, even if a step below panics.
            let _end_hold = EndHoldOnDrop(state);
            let (shown_id, was_notice_set, has_task, on_expiring) = {
                let mut guard = lock(state);
                let was_finished = std::mem::replace(&mut guard.is_finished, true);
                let mut shown_id = None;
                let mut on_expiring = Vec::new();
                if !was_finished {
                    guard.is_expired = true;
                    if !guard.is_notice_stopped {
                        on_expiring = std::mem::take(&mut guard.on_expiring);
                    }
                    if let (Some(notice), Ok(center)) =
                        (guard.notice.take(), super::get_notification_center())
                    {
                        // Same id, so it replaces the pending one and shows now.
                        center.addNotificationRequest_withCompletionHandler(&notice.now, None);
                        shown_id = Some(notice.id);
                    }
                }
                (
                    shown_id,
                    guard.notice_count > 0,
                    !was_finished && guard.pending_work_task.is_some(),
                    on_expiring,
                )
            };
            // Like a combined show of its id, the notice replaces that id's message notifications,
            // and what an extension showed for it.
            if let (Some(id), Ok(center)) = (shown_id, super::get_notification_center()) {
                match super::list_notifications_of_until(center, &id, Some(deadline)) {
                    Some(listing) => {
                        super::remove_message_notifications(center, &id, &listing);
                        super::remove_extension_shown(center, &id, &listing);
                        // Their tracking lives on the OS thread, so we forget it there.
                        dispatch::submit(move || split::remove_tracked(&id));
                    }
                    None => {
                        log_warn!(
                            "UN didn't list the notifications the notice replaces in time, or at \
                             all"
                        );
                    }
                }
            }
            // So every notice call reaches UN before iOS suspends us.
            if was_notice_set {
                if let Ok(center) = super::get_notification_center() {
                    if !super::wait_until_sent_by(center, Some(deadline)) {
                        log_warn!(
                            "UN didn't answer in time, or at all, so the notice's calls may \
                             reach it late"
                        );
                    }
                }
            }
            // Not queued on the OS thread, since iOS must have the request before the hold ends.
            if has_task {
                update_pending_work_request();
            }
            // Last, since these can take the longest.
            for f in on_expiring {
                run_caught(f);
            }
        })
    }));
}

/// Ends the hold when it drops, so a panic before then can't keep it.
#[cfg(target_os = "ios")]
struct EndHoldOnDrop<'a>(&'a Mutex<State>);

#[cfg(target_os = "ios")]
impl Drop for EndHoldOnDrop<'_> {
    fn drop(&mut self) {
        end_hold(self.0);
    }
}

/// Asks iOS for another run while the app has pending work, or drops that request.
#[cfg(target_os = "ios")]
fn update_pending_work_request() {
    if let Err(error) = super::pending_work::update_request() {
        log_error!("couldn't ask iOS to finish the pending notification work later: {error}");
    }
}

#[cfg(target_os = "ios")]
struct PendingWorkTask(Retained<BGTask>);
// SAFETY: a task may be used from any thread.
#[cfg(target_os = "ios")]
unsafe impl Send for PendingWorkTask {}

/// A notice for when iOS stops the app before the work is done.
#[cfg(target_os = "ios")]
struct Notice {
    id: String,
    /// Shows the notice unless it's pushed back again.
    later: Retained<UNNotificationRequest>,
    /// Shows it right away.
    now: Retained<UNNotificationRequest>,
}
// SAFETY: requests can't change once made, so any thread may use them.
#[cfg(target_os = "ios")]
unsafe impl Send for Notice {}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::{
        sync::{
            atomic::{AtomicBool, Ordering::SeqCst},
            Arc,
        },
        time::Duration,
    };

    use block2::RcBlock;

    use super::CompletionInner;
    use crate::{
        completion::{get_pending_count, Completion, PENDING_TESTS},
        dispatch,
        interaction::InteractionKind,
        lock,
    };

    // The hold drops on the OS thread, and nothing runs the main queue in a test binary, so UN's
    // handler waits there the way it would behind a busy main thread.
    #[test]
    fn released_hold_stays_pending_until_un_handler_has_run() {
        let is_called = Arc::new(AtomicBool::new(false));
        let handler = RcBlock::new({
            let is_called = Arc::clone(&is_called);
            move || is_called.store(true, SeqCst)
        });
        let _pending = lock(&PENDING_TESTS);
        let before = get_pending_count();
        drop(Completion::new(CompletionInner::for_response(
            &handler,
            &InteractionKind::Activated,
        )));
        assert!(dispatch::flush(Duration::from_secs(5)));
        assert!(!is_called.load(SeqCst));
        assert_eq!(get_pending_count(), before + 1);
    }
}
