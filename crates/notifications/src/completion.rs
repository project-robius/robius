use std::{
    fmt,
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc,
    },
};

use crate::{dispatch, lifetime, show, sys, Error, Notification, Result};

/// Live `Completion`s, interactions inside a handler call or deferred to the UI, and on Windows
/// the activators COM holds. On Apple a released hold counts until its main-queue release has run,
/// and a response handed to the delegate the crate replaced counts until that delegate is done.
static PENDING: AtomicUsize = AtomicUsize::new(0);
/// Held by tests that change the pending count, since there's one per process.
#[cfg(test)]
pub(crate) static PENDING_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Tells the OS when the app is done with one interaction, or with the work it called
/// [`begin_work`] for: drop it once the work is finished.
/// The OS lets go only after every crate call made before the drop has reached it.
#[must_use = "dropping a Completion tells the OS this interaction or work is done"]
pub struct Completion {
    hold: Option<Hold>,
}

/// Asks the OS to let the app keep running while it finishes work of its own, like sending the
/// message that the user wrote just before leaving the app. Drop the returned `Completion` once
/// that's done, and give it an unfinished notice if the user should hear that it wasn't.
///
/// Call it as the app goes to the background with such work left, or once such work comes up
/// there. How long the app gets is up to the OS, and [`Completion::has_expired`] says when that's
/// over:
///
/// - On iOS it's about 30 seconds, where an app otherwise gets about 5.
/// - On Android it's a minute or more, through a job that starts within moments, network or not.
///   Only Makepad has the job service that takes: with other toolkits this keeps nothing running.
/// - On desktop, apps keep running anyway, so it only keeps a background launch from ending, like
///   any `Completion`.
///
/// It's safe on any thread, and works without the permission to show notifications. For work that
/// may take longer, or that waits for a network, `set_has_pending_work` has the OS start the app
/// again later.
pub fn begin_work() -> Completion {
    Completion::new(sys::begin_work())
}

impl Completion {
    /// Wraps a backend's hold and counts it as pending until it's released.
    pub(crate) fn new(inner: sys::CompletionInner) -> Self {
        add_pending();
        Self {
            hold: Some(Hold(Some(Arc::new(inner)))),
        }
    }

    /// If the OS takes the app's running time back before this drops, shows `notice` the platform's
    /// way; dropping it first removes a notice that hasn't shown yet. The notice needs an id set
    /// with `set_id`, so the app can cancel it once it has shown; `cancel` and `cancel_all` don't
    /// take back one that hasn't.
    ///
    /// On iOS it waits with the system under that id until it shows: setting it replaces a
    /// scheduled notification with that id, and clearing it or dropping this removes whatever is
    /// scheduled under that id. Give it an id that no scheduled notification and no other live
    /// `Completion`'s notice uses.
    pub fn set_unfinished_notice(&self, notice: Notification) -> Result<()> {
        if notice.options.id.is_empty() {
            return Err(Error::InvalidNotification);
        }
        let notice = show::prepare_notice(notice.options)?;
        if let Some(inner) = self.hold.as_ref().and_then(|hold| hold.0.clone()) {
            dispatch::submit(move || inner.set_unfinished_notice(notice));
        }
        Ok(())
    }

    /// Whether the OS took the app's running time back before this dropped. If it had an unfinished
    /// notice then, the user has seen it.
    pub fn has_expired(&self) -> bool {
        self.hold
            .as_ref()
            .and_then(|hold| hold.0.as_ref())
            .is_some_and(|inner| inner.has_expired())
    }

    /// Runs `f` once if the OS takes the app's running time back before this drops, or right away
    /// if it already did. That's the last chance to stop what mustn't go on while the app is
    /// suspended: for example, iOS kills an app that it suspends in the middle of writing to a
    /// database in an app group's container.
    ///
    /// It runs on the thread the OS calls in on, usually the main thread. iOS suspends the app only
    /// once it returns, but kills an app that takes longer than a few seconds for that. On desktop,
    /// the OS never takes the time back, so it never runs.
    pub fn on_expiring(&self, f: impl FnOnce() + Send + 'static) {
        if let Some(inner) = self.hold.as_ref().and_then(|hold| hold.0.as_ref()) {
            inner.on_expiring(Box::new(f));
        }
    }

    /// Takes back the notice `set_unfinished_notice` set, e.g. once what it warned about is done
    /// while other work goes on.
    pub fn clear_unfinished_notice(&self) {
        if let Some(inner) = self.hold.as_ref().and_then(|hold| hold.0.clone()) {
            dispatch::submit(move || inner.clear_unfinished_notice());
        }
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        let Some(hold) = self.hold.take() else {
            return;
        };
        // The app is done now, even though the OS hold waits for its earlier calls.
        if let Some(inner) = &hold.0 {
            inner.stop_unfinished_notice();
        }
        // Behind every earlier call, then behind whatever the backend still has queued.
        dispatch::submit(move || sys::run_after_os_effects(Box::new(move || drop(hold))));
    }
}

impl fmt::Debug for Completion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Completion").finish_non_exhaustive()
    }
}

/// The backend's hold on the OS. However it gets dropped, the OS is released first,
/// and only then does the interaction stop counting as pending.
struct Hold(Option<Arc<sys::CompletionInner>>);

impl Drop for Hold {
    fn drop(&mut self) {
        drop(self.0.take());
        remove_pending();
    }
}

pub(crate) fn get_pending_count() -> usize {
    PENDING.load(SeqCst)
}

pub(crate) fn add_pending() {
    PENDING.fetch_add(1, SeqCst);
    lifetime::note_needed();
}

pub(crate) fn remove_pending() {
    if PENDING.fetch_sub(1, SeqCst) == 1 {
        lifetime::queue_idle_check();
    }
}
