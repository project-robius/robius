//! Linux backend: the `org.freedesktop.Notifications` D-Bus service, on X11 and Wayland alike.
//! D-Bus calls and signals go through the crate's OS thread, except the closes at exit. A single
//! instance's hand-offs come through a socket of their own.

mod alarm;
mod bus;
mod desktop_entry;
mod instance;

use std::env;

use super::Scheduling;
use crate::{
    callback::Callback,
    dispatch,
    identity::{AppIdentity, Launch},
    lifetime::Pause,
    notification::NotificationOptions,
    Error, NotificationSettings, PermissionOptions, Result, SettingsScope,
};

pub(crate) use alarm::{cancel_wake, wake_at};
pub(crate) use bus::{
    cancel, cancel_all, check_available, get_active_notification_ids,
    has_notifications_needing_process, run_exit_steps, set_app_badge, show, show_may_have_happened,
    update_after_reply, update_progress,
};

pub(crate) const SUPPORTED: bool = true;
/// The crate's scheduler fires `scheduled_time`, so `show` never sees one.
pub(crate) const SCHEDULING: Scheduling = Scheduling::InProcess;
pub(crate) const EXITS_WITH_UI: bool = true;
pub(crate) const OPENS_SETTINGS: bool = false;

/// What `robius-push` has D-Bus start the app with for a push, which is a background launch, too.
const BACKGROUND_LAUNCH_ARG: &str = "--background-launch";

/// A missing daemon only shows up once the OS thread calls it.
pub(crate) fn get_unavailable_error() -> Option<Error> {
    None
}

/// Daemons show each notification on its own, with nothing to stack a conversation's under.
pub(crate) fn splits_messages() -> bool {
    false
}

pub(crate) fn register_app(identity: &AppIdentity) -> Result<Launch> {
    let app = identity.clone();
    dispatch::queue(move || bus::set_identity(app))?;
    // After the only step that can fail, so a registration the app tries again can't find this
    // process holding the instance lock already.
    if identity.single_instance {
        let is_background = identity.background_launch
            || env::args_os().any(|argument| argument == BACKGROUND_LAUNCH_ARG);
        return Ok(instance::elect(&identity.id, is_background));
    }
    Ok(Launch::Normal)
}

pub(crate) fn init_interaction_listener() -> Result<()> {
    dispatch::queue(bus::connect)
}

pub(crate) fn init_os_thread() {}

pub(crate) fn remove_conversation(_conversation_id: &str) -> Result<()> {
    Ok(())
}

pub(crate) fn remove_all_conversations() -> Result<()> {
    Ok(())
}

pub(crate) fn set_has_pending_work(_has_pending_work: bool) -> Result<()> {
    Ok(())
}

/// Linux has no per-app permission, so it's granted whenever a daemon answers.
pub(crate) fn request_permission(_options: PermissionOptions, callback: Callback<bool>) {
    callback.send(bus::query_daemon().map(|()| true));
}

pub(crate) fn get_notification_settings(
    _scope: SettingsScope,
    callback: Callback<NotificationSettings>,
) {
    callback.send(bus::query_daemon().map(|()| NotificationSettings {
        enabled: true,
        urgency: None,
        sound_enabled: None,
        badge_enabled: None,
        customized_by_user: None,
        priority_conversation: None,
    }));
}

pub(crate) fn open_notification_settings(_scope: SettingsScope) -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn unregister_app(_identity: &AppIdentity) -> Result<()> {
    Ok(())
}

/// Clicks still come to the process that showed the notification, so only hand-offs pause.
pub(crate) fn pause_activations(_reason: Pause) {
    instance::pause();
}

pub(crate) fn resume_activations() {
    instance::resume();
}

pub(crate) fn close_activations_if(is_idle: impl FnOnce() -> bool) -> bool {
    instance::close_if(is_idle)
}

/// Earlier jobs' D-Bus calls were all sent before this job runs.
pub(crate) fn run_after_os_effects(then: Box<dyn FnOnce() + Send>) {
    then();
}

/// Nothing suspends a desktop app, so there's no time to ask for.
pub(crate) fn begin_work() -> CompletionInner {
    CompletionInner::default()
}

/// Nothing holds a desktop app's process, so there's nothing to release.
#[derive(Default)]
pub(crate) struct CompletionInner {}

impl CompletionInner {
    pub(crate) fn has_expired(&self) -> bool {
        false
    }

    pub(crate) fn on_expiring(&self, _f: Box<dyn FnOnce() + Send>) {}

    /// The app keeps running, so the notice never has to show.
    pub(crate) fn set_unfinished_notice(&self, _notice: NotificationOptions) {}

    pub(crate) fn clear_unfinished_notice(&self) {}

    pub(crate) fn stop_unfinished_notice(&self) {}
}
