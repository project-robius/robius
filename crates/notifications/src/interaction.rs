//! Routes interactions from the backends to the app's handlers, all on the callback thread.

use std::{
    collections::VecDeque,
    fmt,
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        Arc, Condvar, Mutex, PoisonError,
    },
};

use crate::{
    callback,
    completion::{add_pending, remove_pending, Completion},
    lazy_thread::catch_panic,
    lifetime, lock, sys, Error, Result,
};

type BackgroundHandler = dyn Fn(Interaction, Completion) -> Delivery + Send + Sync;
type UiHandler = dyn Fn(Interaction) + Send + Sync;

static ROUTING: Mutex<Routing> = Mutex::new(Routing::new());
static UI_CALL_FINISHED: Condvar = Condvar::new();
static UI_HANDLER_WAS_SET: AtomicBool = AtomicBool::new(false);
static ANY_ARRIVED: AtomicBool = AtomicBool::new(false);

/// What the user did with one of this app's notifications.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Interaction {
    /// The notification's id, or empty when the interaction names none (opening the app, `ResumeWork`).
    pub notification_id: String,
    /// What the user did.
    pub kind: InteractionKind,
    /// The metadata the notification was shown with. A tap on a Windows conversation header
    /// carries none.
    pub metadata: Vec<(String, String)>,
    /// An opaque token to hand to the toolkit's window activation, when the platform gives one.
    /// Use it in the same turn it reaches your UI, before other work, since it's short-lived.
    pub activation_token: Option<String>,
}

/// What the user did.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InteractionKind {
    /// Tapped the notification, or with an empty id asked to open the app. A reply action the
    /// platform can't take text for also arrives as this.
    Activated,
    /// Dismissed it; only for notifications shown with `set_reports_dismissal(true)`.
    Dismissed,
    /// Pressed an action button.
    Action {
        /// The pressed [`Action`](crate::Action)'s id.
        id: String,
    },
    /// Sent a quick reply.
    Reply {
        /// The quick-reply [`Action`](crate::Action)'s id.
        action_id: String,
        /// What the user typed.
        text: String,
    },
    /// Asked for the app's own notification settings screen (Apple).
    OpenSettings,
    /// Opened a conversation from a system surface, like an Android launcher shortcut.
    OpenConversation {
        /// The [`Conversation`](crate::Conversation)'s id.
        conversation_id: String,
    },
    /// iOS, or Android with Makepad, started the app to finish work it reported with
    /// `set_has_pending_work`.
    ResumeWork,
}

/// What the background handler did with an interaction.
#[derive(Debug)]
pub enum Delivery {
    /// Handled (or ignored) here.
    Handled,
    /// Hold it for the UI handler, which may not exist yet.
    DeferToUi(Interaction),
}

/// Keeps the UI handler installed. Dropping it removes the handler. On Windows, in an app
/// that called `register_app`, it also hands new clicks to the next launch until a UI handler
/// is set again, passing on any that still reaches this process. Without `register_app`, an
/// unpackaged app gets no new clicks until then. On Windows and Linux, later single-instance
/// launches don't hand off to this process until then either.
///
/// Dropping it anywhere but on the crate's callback thread also waits for a UI handler call in
/// progress, so don't drop it on a thread that the UI handler may be waiting for.
#[must_use = "dropping the guard removes the UI handler"]
pub struct UiHandlerGuard {
    _private: (),
}

impl Drop for UiHandlerGuard {
    fn drop(&mut self) {
        let mut routing = lock(&ROUTING);
        let handler = routing.ui.take();
        // Paused along with the removal, so a UI handler set from here on resumes after it.
        lifetime::pause_while_ui_gone();
        // A handler dropping its own guard would wait for itself.
        if !callback::is_callback_thread() {
            while routing.ui_call_in_progress {
                routing = UI_CALL_FINISHED
                    .wait(routing)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
        drop(routing);
        // The app's handler drops outside the lock, in case dropping it calls the crate.
        drop(handler);
    }
}

impl fmt::Debug for UiHandlerGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UiHandlerGuard").finish_non_exhaustive()
    }
}

/// Sets the handler for every interaction; call it at process start, before any UI (iOS: before
/// launch finishes). It runs on the crate's callback thread and must not block.
pub fn set_interaction_handler<F>(handler: F) -> Result<()>
where
    F: Fn(Interaction, Completion) -> Delivery + Send + Sync + 'static,
{
    if lock(&ROUTING).background.is_some() {
        return Err(Error::HandlerAlreadySet);
    }
    let is_listening = start_listening()?;
    {
        let mut routing = lock(&ROUTING);
        if routing.background.is_some() {
            return Err(Error::HandlerAlreadySet);
        }
        routing.background = Some(Arc::new(handler));
    }
    if is_listening {
        callback::run(pump);
    }
    Ok(())
}

/// Sets the handler for interactions the background handler deferred, or for all without one.
/// Dropping the guard makes them queue again, e.g. while an Android process has no UI. On
/// Windows, new clicks then go to the next launch with `register_app`, and don't reach an
/// unpackaged app without it, until a UI handler is set again.
pub fn set_ui_interaction_handler<F>(handler: F) -> Result<UiHandlerGuard>
where
    F: Fn(Interaction) + Send + Sync + 'static,
{
    if lock(&ROUTING).ui.is_some() {
        return Err(Error::HandlerAlreadySet);
    }
    let is_listening = start_listening()?;
    {
        let mut routing = lock(&ROUTING);
        if routing.ui.is_some() {
            return Err(Error::HandlerAlreadySet);
        }
        routing.ui = Some(Arc::new(handler));
        // Along with the install, so it always comes after a dropped guard's pause.
        if is_listening {
            lifetime::resume_for_ui();
        }
    }
    UI_HANDLER_WAS_SET.store(true, SeqCst);
    lifetime::note_needed();
    // Only now, so an idle check that went idle without seeing this handler is taken back. Also
    // without notifications, where `hold_process` works too.
    lifetime::resume_after_idle();
    if is_listening {
        callback::run(pump);
    }
    Ok(UiHandlerGuard { _private: () })
}

/// Queues an interaction and its OS hold for the handlers; never blocks on app code.
pub(crate) fn deliver(interaction: Interaction, completion: Completion) {
    ANY_ARRIVED.store(true, SeqCst);
    lock(&ROUTING).waiting.push_back((interaction, completion));
    callback::run(pump);
}

/// Like `deliver`, unless new interactions go to the next launch (Windows clicks, and hand-offs on
/// Windows and Linux), which leaves this one to the caller. It's judged under the routing lock,
/// which a dropping guard and `on_app_exit` hold as they start handing them on, so none lands here
/// once the UI handler is gone or the app exits. Returns whether it queued it.
#[cfg_attr(
    not(any(
        target_os = "windows",
        all(target_os = "linux", not(target_env = "ohos"))
    )),
    allow(dead_code)
)]
pub(crate) fn deliver_unless_handed_on(
    interaction: Interaction,
    completion: impl FnOnce() -> Completion,
) -> bool {
    let mut routing = lock(&ROUTING);
    if lifetime::hands_clicks_on() {
        return false;
    }
    ANY_ARRIVED.store(true, SeqCst);
    routing.waiting.push_back((interaction, completion()));
    drop(routing);
    callback::run(pump);
    true
}

/// Runs `f` under the routing lock, so `f` and others under it see each other's work whole.
pub(crate) fn with_routing_locked<R>(f: impl FnOnce() -> R) -> R {
    let _routing = lock(&ROUTING);
    f()
}

/// Whether a UI handler is set right now, so this process has a UI, even if it doesn't show it.
#[cfg_attr(
    not(any(
        target_os = "windows",
        all(target_os = "linux", not(target_env = "ohos"))
    )),
    allow(dead_code)
)]
pub(crate) fn has_ui_handler() -> bool {
    lock(&ROUTING).ui.is_some()
}

/// Whether a UI handler was ever set, which means this process isn't a background launch.
pub(crate) fn was_ui_handler_set() -> bool {
    UI_HANDLER_WAS_SET.load(SeqCst)
}

pub(crate) fn has_any_arrived() -> bool {
    ANY_ARRIVED.load(SeqCst)
}

struct Routing {
    background: Option<Arc<BackgroundHandler>>,
    ui: Option<Arc<UiHandler>>,
    /// Interactions that came before a handler that takes them, with their OS holds.
    waiting: VecDeque<(Interaction, Completion)>,
    /// Interactions the background handler deferred, waiting for a UI handler.
    deferred: VecDeque<Interaction>,
    ui_call_in_progress: bool,
}

impl Routing {
    const fn new() -> Self {
        Self {
            background: None,
            ui: None,
            waiting: VecDeque::new(),
            deferred: VecDeque::new(),
            ui_call_in_progress: false,
        }
    }
}

enum Step {
    Background(Arc<BackgroundHandler>, Interaction, Completion),
    Ui(Arc<UiHandler>, Interaction, Option<Completion>),
}

/// The first handler of either kind starts the callback thread and installs the OS listeners.
/// Where notifications can't work there's nothing to listen to, so it returns false.
fn start_listening() -> Result<bool> {
    static INSTALLED: Mutex<bool> = Mutex::new(false);
    if sys::ensure_available().is_err() {
        return Ok(false);
    }
    // Started first, so a failed spawn leaves no listener delivering into a dead queue.
    callback::start()?;
    let mut installed = lock(&INSTALLED);
    if !*installed {
        sys::init_interaction_listener()?;
        *installed = true;
    }
    Ok(true)
}

/// On the callback thread: hands every queued interaction that has a handler to it, in order.
fn pump() {
    while let Some(step) = take_next_step() {
        match step {
            Step::Background(handler, interaction, completion) => {
                let delivery = catch_panic(|| handler(interaction, completion));
                if let Some(Delivery::DeferToUi(interaction)) = delivery {
                    add_pending();
                    lock(&ROUTING).deferred.push_back(interaction);
                }
                // Only now, so the pending count can't dip to zero between the handler and the deferral.
                remove_pending();
            }
            Step::Ui(handler, interaction, completion) => {
                catch_panic(|| handler(interaction));
                lock(&ROUTING).ui_call_in_progress = false;
                UI_CALL_FINISHED.notify_all();
                drop(completion);
                remove_pending();
            }
        }
    }
}

/// Takes the next interaction a handler is waiting for. Deferred ones go first, since they came
/// before anything still waiting, and each is counted as pending until its handler call ends.
fn take_next_step() -> Option<Step> {
    let mut routing = lock(&ROUTING);
    let routing = &mut *routing;
    if let Some(handler) = routing.ui.clone() {
        if let Some(interaction) = routing.deferred.pop_front() {
            routing.ui_call_in_progress = true;
            return Some(Step::Ui(handler, interaction, None));
        }
    }
    if let Some(handler) = routing.background.clone() {
        let (interaction, completion) = routing.waiting.pop_front()?;
        add_pending();
        return Some(Step::Background(handler, interaction, completion));
    }
    let handler = routing.ui.clone()?;
    let (interaction, completion) = routing.waiting.pop_front()?;
    add_pending();
    routing.ui_call_in_progress = true;
    Some(Step::Ui(handler, interaction, Some(completion)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactions_are_queued_until_a_handler_is_set() {
        let _pending = lock(&crate::completion::PENDING_TESTS);
        let interaction = Interaction {
            notification_id: "queued".to_owned(),
            kind: InteractionKind::Action {
                id: "ok".to_owned(),
            },
            metadata: vec![("k".to_owned(), "v".to_owned())],
            activation_token: None,
        };
        deliver(
            interaction.clone(),
            Completion::new(sys::CompletionInner::default()),
        );

        let routing = lock(&ROUTING);
        let queued = routing.waiting.back().map(|(interaction, _)| interaction);
        assert_eq!(queued, Some(&interaction));
    }

    #[test]
    fn work_runs_under_the_routing_lock() {
        assert!(with_routing_locked(|| ROUTING.try_lock().is_err()));
    }
}
