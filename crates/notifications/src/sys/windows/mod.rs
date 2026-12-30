//! Windows backend: WinRT toasts, with a COM activator that gets clicks, buttons and replies to the
//! app, starting it again when it isn't running.

mod activator;
mod badge;
mod icon;
mod identity;
mod images;
mod toast_xml;
mod worker;

use std::{
    io,
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    time::{Duration, SystemTime},
};

use windows::{
    core::h,
    Foundation::{AsyncOperationCompletedHandler, Uri},
    System::Launcher,
    Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED},
};

use super::Scheduling;
use crate::{
    callback::Callback,
    dispatch,
    identity::{AppIdentity, Launch},
    keep_first_error,
    lifetime::Pause,
    notification::NotificationOptions,
    show::ReplyUpdateOptions,
    Error, NotificationSettings, PermissionOptions, Result, SettingsScope,
};

pub(crate) const SUPPORTED: bool = true;
/// Windows shows scheduled toasts itself, even after the app exited.
pub(crate) const SCHEDULING: Scheduling = Scheduling::Os;
pub(crate) const EXITS_WITH_UI: bool = true;
pub(crate) const OPENS_SETTINGS: bool = true;

/// How long `on_app_exit` waits for this process to stop taking clicks and pass on the last ones.
const EXIT_PAUSE_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) fn get_unavailable_error() -> Option<Error> {
    identity::is_elevated().then_some(Error::Unsupported)
}

pub(crate) fn splits_messages() -> bool {
    true
}

pub(crate) fn register_app(app: &AppIdentity) -> Result<Launch> {
    identity::register_app(app)
}

pub(crate) fn init_interaction_listener() -> Result<()> {
    // Clicks need an identity with its activator, derived from the executable if the app set none.
    dispatch::queue(|| {
        if let Err(error) = worker::with_state(|_| Ok(())) {
            log_error!("couldn't set up toast notifications: {error}");
        }
    })
}

pub(crate) fn run_exit_steps() {
    activator::wait_until_paused(EXIT_PAUSE_TIMEOUT);
}

/// Windows keeps the app's toasts after it exits, and with `register_app` starts it for their
/// clicks.
pub(crate) fn has_notifications_needing_process() -> bool {
    false
}

pub(crate) fn init_os_thread() {
    // Every WinRT and COM object here lives in the multithreaded apartment, so none of them
    // ever needs the app's UI thread.
    if let Err(error) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
        log_error!("couldn't initialize COM for notifications: {error}");
    }
}

pub(crate) fn show(options: &NotificationOptions) -> Result<()> {
    worker::with_state(|state| state.show(options))
}

pub(crate) fn show_may_have_happened() -> bool {
    false
}

/// A toast takes PNG, JPEG and GIF pictures only.
pub(crate) fn check_message_image(image: &Path) -> Result<()> {
    images::check_type(image)
}

pub(crate) fn update_progress(options: &NotificationOptions) -> Result<()> {
    worker::with_state(|state| state.update_progress(options))
}

pub(crate) fn cancel(id: &str) -> Result<()> {
    worker::with_state(|state| state.cancel(id))
}

pub(crate) fn cancel_all() -> Result<()> {
    worker::with_state(worker::State::cancel_all)
}

pub(crate) fn remove_conversation(_conversation_id: &str) -> Result<()> {
    Ok(())
}

pub(crate) fn remove_all_conversations() -> Result<()> {
    Ok(())
}

pub(crate) fn update_after_reply(id: &str, update: ReplyUpdateOptions) -> Result<()> {
    worker::with_state(|state| state.update_after_reply(id, update))
}

pub(crate) fn set_app_badge(count: u32) -> Result<()> {
    badge::set_app_badge(count)
}

pub(crate) fn set_has_pending_work(_has_pending_work: bool) -> Result<()> {
    Ok(())
}

pub(crate) fn request_permission(_options: PermissionOptions, callback: Callback<bool>) {
    // Windows never asks; the user turns an app's notifications on or off in Settings.
    callback.send(worker::with_state(|state| state.is_enabled()));
}

pub(crate) fn get_notification_settings(
    _scope: SettingsScope,
    callback: Callback<NotificationSettings>,
) {
    // Windows only has the app-wide switch, so every scope reports that.
    let settings =
        worker::with_state(|state| state.is_enabled()).map(|enabled| NotificationSettings {
            enabled,
            urgency: None,
            sound_enabled: None,
            badge_enabled: None,
            customized_by_user: None,
            priority_conversation: None,
        });
    callback.send(settings);
}

pub(crate) fn open_notification_settings(_scope: SettingsScope) -> Result<()> {
    // Windows has no public per-app or per-channel settings URI, so every scope lands on the
    // system notification settings page.
    let launch = Launcher::LaunchUriAsync(&Uri::CreateUri(h!("ms-settings:notifications"))?)?;
    launch.SetCompleted(&AsyncOperationCompletedHandler::new(|launch, _status| {
        // WinRT calls this, so a panic mustn't unwind into it.
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if !launch.is_some_and(|launch| matches!(launch.GetResults(), Ok(true))) {
                log_warn!("the notification settings didn't open");
            }
        }));
        Ok(())
    }))?;
    Ok(())
}

pub(crate) fn get_active_notification_ids(callback: Callback<Vec<String>>) {
    callback.send(worker::with_state(worker::State::read_active_ids));
}

pub(crate) fn unregister_app(app: &AppIdentity) -> Result<()> {
    identity::unregister_app(app)
}

pub(crate) fn pause_activations(reason: Pause) {
    activator::pause(reason);
}

pub(crate) fn resume_activations() {
    activator::resume();
}

pub(crate) fn close_activations_if(is_idle: impl FnOnce() -> bool) -> bool {
    activator::close_calls_if(is_idle)
}

pub(crate) fn run_after_os_effects(then: Box<dyn FnOnce() + Send>) {
    then();
}

/// Nothing suspends a desktop app, so there's no time to ask for.
pub(crate) fn begin_work() -> CompletionInner {
    CompletionInner::default()
}

/// Windows doesn't hold an app's process for an interaction, so there's nothing to release.
#[derive(Default)]
pub(crate) struct CompletionInner {}

impl CompletionInner {
    pub(crate) fn has_expired(&self) -> bool {
        false
    }

    pub(crate) fn on_expiring(&self, _f: Box<dyn FnOnce() + Send>) {}

    pub(crate) fn set_unfinished_notice(&self, _notice: NotificationOptions) {}

    pub(crate) fn clear_unfinished_notice(&self) {}

    pub(crate) fn stop_unfinished_notice(&self) {}
}

pub(crate) fn check_available() -> Result<()> {
    Ok(())
}

pub(crate) fn wake_at(_deadline: SystemTime) -> Result<()> {
    Ok(())
}

pub(crate) fn cancel_wake() {}

impl From<windows::core::Error> for Error {
    fn from(error: windows::core::Error) -> Self {
        Error::Platform(format!("a Windows call failed: {error}"))
    }
}

/// Removing something that's already gone is fine.
fn ignore_not_found(result: windows::core::Result<()>) -> Result<()> {
    // HRESULT_FROM_WIN32(ERROR_NOT_FOUND)
    const NOT_FOUND: u32 = 0x8007_0490;
    match result {
        Err(error) if error.code().0 as u32 == NOT_FOUND => Ok(()),
        result => Ok(result?),
    }
}

/// Deletes a file, which is fine when it's already gone.
fn delete_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}
