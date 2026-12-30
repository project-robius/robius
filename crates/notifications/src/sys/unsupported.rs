//! The backend for platforms without notifications, and the reference for what every backend has.
//! "Caller" items never wait on the OS (but the single-instance election); "OS thread" ones may,
//! in call order.

use std::time::SystemTime;

use super::Scheduling;
use crate::{
    callback::Callback,
    identity::{AppIdentity, Launch},
    lifetime::Pause,
    notification::NotificationOptions,
    show::ReplyUpdateOptions,
    Error, NotificationSettings, PermissionOptions, Result, SettingsScope,
};

/// Whether notifications work here at all.
pub(crate) const SUPPORTED: bool = false;
/// Who fires `scheduled_time`: the OS (Apple, Windows), the crate's scheduler (Android, Linux), or nobody.
pub(crate) const SCHEDULING: Scheduling = Scheduling::Unsupported;
/// Whether `on_app_exit` has work: false where a UI can go while the process stays (Android, iOS).
pub(crate) const EXITS_WITH_UI: bool = false;
/// Whether `open_notification_settings` has a page to open.
pub(crate) const OPENS_SETTINGS: bool = false;

// Caller:

/// An error every call gets, known without asking the OS (elevated Windows run, no app bundle).
pub(crate) fn get_unavailable_error() -> Option<Error> {
    Some(Error::Unsupported)
}

/// Whether `MessageLayout::Native` posts one notification per message here. `show` then gets
/// options whose `splits_messages()` holds, and splits them itself.
pub(crate) fn splits_messages() -> bool {
    false
}

/// Core has validated `identity`. A backend that can tell a notification launch early records it
/// with `identity::set_launch` before anything that can fail.
pub(crate) fn register_app(_identity: &AppIdentity) -> Result<Launch> {
    Ok(Launch::Normal)
}

/// Runs when the first handler is set, and only where `get_unavailable_error()` is `None`.
pub(crate) fn init_interaction_listener() -> Result<()> {
    Ok(())
}

/// `on_app_exit`'s platform step; returns within 1 s.
pub(crate) fn run_exit_steps() {}

/// Whether notifications this process showed still need it to run: only it gets their
/// interactions, and they can go once it exits (Linux). Right after that starts, the backend calls
/// `lifetime::note_needed`, and once it stops, it queues an idle check with
/// `lifetime::queue_idle_check`.
pub(crate) fn has_notifications_needing_process() -> bool {
    false
}

// OS thread:

/// Runs once, before the OS thread's first job.
pub(crate) fn init_os_thread() {}

pub(crate) fn show(_options: &NotificationOptions) -> Result<()> {
    Err(Error::Unsupported)
}

/// Right after a failed `show`: whether the OS may have taken it anyway.
pub(crate) fn show_may_have_happened() -> bool {
    false
}

/// Dropped if the notification isn't showing.
pub(crate) fn update_progress(_options: &NotificationOptions) -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn cancel(_id: &str) -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn cancel_all() -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn remove_conversation(_conversation_id: &str) -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn remove_all_conversations() -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn update_after_reply(_id: &str, _update: ReplyUpdateOptions) -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn set_app_badge(_count: u32) -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn set_has_pending_work(_has_pending_work: bool) -> Result<()> {
    Ok(())
}

pub(crate) fn request_permission(_options: PermissionOptions, callback: Callback<bool>) {
    callback.send(Err(Error::Unsupported));
}

pub(crate) fn get_notification_settings(
    _scope: SettingsScope,
    callback: Callback<NotificationSettings>,
) {
    callback.send(Err(Error::Unsupported));
}

pub(crate) fn open_notification_settings(_scope: SettingsScope) -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn get_active_notification_ids(callback: Callback<Vec<String>>) {
    callback.send(Err(Error::Unsupported));
}

/// Core waits for it, both for `unregister_app` and for `--unregister-notifications`.
pub(crate) fn unregister_app(_identity: &AppIdentity) -> Result<()> {
    Ok(())
}

/// Runs each time the pause gets stronger, and returns once no new activation can reach this
/// process. One already on its way still arrives under `ForIdleCheck`, so the idle check sees it,
/// and stronger reasons refuse it, so its sender can try the next process. A sender that won't
/// try again gets its activation passed on to the next process instead, from the moment
/// `lifetime::hands_clicks_on` says so.
pub(crate) fn pause_activations(_reason: Pause) {}

/// Takes activations again after `pause_activations`, and after `close_activations_if` closed
/// them, which a UI handler set after the idle handler ran takes back. Does nothing when not
/// paused.
pub(crate) fn resume_activations() {}

/// On the callback thread, as an idle process decides to exit: refuses activations until
/// `resume_activations` if `is_idle` still holds, judged so that none can arrive in between.
/// Returns whether it did.
pub(crate) fn close_activations_if(is_idle: impl FnOnce() -> bool) -> bool {
    is_idle()
}

/// Calls `then` once what earlier jobs handed to the OS has reached it.
pub(crate) fn run_after_os_effects(then: Box<dyn FnOnce() + Send>) {
    then();
}

/// Asks the OS for time to finish the app's own work; safe from any thread.
pub(crate) fn begin_work() -> CompletionInner {
    CompletionInner::default()
}

/// What a `Completion` holds here; dropping it releases the hold. It's `Send + Sync`, since the
/// OS thread prepares its notice while the app still holds the `Completion`.
#[derive(Default)]
pub(crate) struct CompletionInner {}

impl CompletionInner {
    /// Whether the OS took the time back before this dropped.
    pub(crate) fn has_expired(&self) -> bool {
        false
    }

    /// Adds what runs if the OS takes the time back before this dropped, or runs it now if it
    /// already did.
    pub(crate) fn on_expiring(&self, _f: Box<dyn FnOnce() + Send>) {}

    /// On the OS thread: prepares `notice`, to show if this hold expires before it drops.
    pub(crate) fn set_unfinished_notice(&self, _notice: NotificationOptions) {}

    /// On the OS thread: takes the notice back, so nothing shows if this hold expires, until
    /// another one is set.
    pub(crate) fn clear_unfinished_notice(&self) {}

    /// On the thread that drops the `Completion`: the notice mustn't show from now on, though
    /// the hold lasts until the app's earlier calls reach the OS. It must return at once.
    pub(crate) fn stop_unfinished_notice(&self) {}
}

// Only meaningful where `SCHEDULING` is `InProcess`:

/// A cheap "could a show succeed" check, on the OS thread.
pub(crate) fn check_available() -> Result<()> {
    Err(Error::Unsupported)
}

/// Calls `schedule::wake` at this wall-clock time.
pub(crate) fn wake_at(_deadline: SystemTime) -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn cancel_wake() {}
