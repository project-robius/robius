//! When a process without a UI can end, and what the crate does at exit.

use std::{
    fmt,
    sync::{
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering::SeqCst},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use crate::{
    callback, completion, dispatch,
    identity::{self, Launch},
    interaction, lock, schedule, sys, Error, Result,
};

/// How long a notification launch waits for its first interaction (COM's server start window).
const FIRST_INTERACTION_WAIT: Duration = Duration::from_secs(60);
/// How long `on_app_exit` waits for earlier calls to reach the OS.
const EXIT_FLUSH_TIMEOUT: Duration = Duration::from_secs(1);
/// Whether the app ends its own processes: not on Android and iOS, whose OS does, nor in
/// WebAssembly, which has no process of its own to end.
const APP_ENDS_PROCESSES: bool =
    sys::EXITS_WITH_UI || (!sys::SUPPORTED && !cfg!(target_family = "wasm"));

// What the app last said with `set_quits_when_idle`.
const NOT_SAID: u8 = 0;
const QUITS: u8 = 1;
const STAYS: u8 = 2;

type IdleHandler = Box<dyn Fn() + Send + Sync>;

static IDLE_HANDLER: OnceLock<IdleHandler> = OnceLock::new();
static NOTIFICATION_LAUNCH_AT: OnceLock<Instant> = OnceLock::new();
static QUITS_WHEN_IDLE: AtomicU8 = AtomicU8::new(NOT_SAID);
static HAS_PENDING_WORK: AtomicBool = AtomicBool::new(false);
/// Live `ProcessHold`s: the app's, and the crate's own for shows on their way to the OS thread.
static HOLDS: AtomicUsize = AtomicUsize::new(0);
/// Goes up right after anything starts needing the process, so an idle check can tell whether
/// that happened while it looked.
static NEEDED_GENERATION: AtomicUsize = AtomicUsize::new(0);
static IDLE_CHECK_QUEUED: AtomicBool = AtomicBool::new(false);
static WENT_IDLE: AtomicBool = AtomicBool::new(false);
static EXITED: AtomicBool = AtomicBool::new(false);
static PAUSED_WHILE_UI_GONE: AtomicBool = AtomicBool::new(false);
static PAUSED_FOR_GOOD: AtomicBool = AtomicBool::new(false);
// Only the OS thread changes this. The idle decision and `hold_process` both happen under it, so a
// hold comes either before the decision, which sees it, or after it, which refuses it.
static PAUSE: Mutex<Pause> = Mutex::new(Pause::Running);

/// Why activations are paused, weakest first: a stronger reason replaces a weaker one.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Pause {
    Running,
    ForIdleCheck,
    WhileUiGone,
    ForGood,
}

/// Runs `on_idle` once on the callback thread when a process without a UI has nothing left to do:
/// one the OS started only for notification interactions, or one that `set_quits_when_idle` lets
/// end. The app ends the process there.
pub fn set_idle_handler<F>(on_idle: F) -> Result<()>
where
    F: Fn() + Send + Sync + 'static,
{
    IDLE_HANDLER
        .set(Box::new(on_idle))
        .map_err(|_| Error::HandlerAlreadySet)?;
    queue_idle_check();
    Ok(())
}

/// Says whether this process, which has no UI, ends through the idle handler once nothing needs it
/// any more. Call it with `true` when a background launch the app started for its own reasons,
/// like a push, has done that work, and take a `hold_process` for work that comes later, which
/// keeps the process running whatever this says. `false` keeps it running until `true` again.
/// Until it's called, only a launch for notification interactions ends that way, and `false` keeps
/// one of those running too. On Linux, where only this process gets its notifications'
/// interactions, the end also waits for the ones it showed to close and the ones it scheduled to
/// show.
///
/// It does nothing once a UI handler was set, and on Android and iOS, where the OS ends the app's
/// processes. A launch whose UI hasn't set one yet looks like one without a UI, so for this end the
/// crate leaves `on_app_exit` to the app's exit, and a UI handler set later takes the end back.
/// A `false` that comes once the idle handler runs is too late to keep the process: for work that
/// mustn't be cut off, take a `hold_process`, which says when it's too late.
pub fn set_quits_when_idle(quits: bool) {
    {
        // Under the lock that the idle decision is made under, so the decision sees this or came first.
        let _pause = lock(&PAUSE);
        QUITS_WHEN_IDLE.store(if quits { QUITS } else { STAYS }, SeqCst);
    }
    if quits {
        queue_idle_check();
    } else {
        note_needed();
    }
}

/// Keeps this process from ending through the idle handler until the returned hold drops,
/// whatever `set_quits_when_idle` says. Take it on the thread that gets new work, like a push,
/// before handing the work on, and move it along with the work until that's done, so the process
/// can't end while the work is on its way. It's cheap and safe on any thread.
///
/// Returns `None` once the process is ending: its idle handler runs or ran, `on_app_exit` was
/// called, or `register_app` returned `Launch::Exit`. Then the work came too late for this process,
/// unless a UI handler set later takes the idle handler's end back, after which holds work again.
///
/// On Android and iOS, where the OS ends the app's processes, a hold doesn't keep the process
/// running: the time the OS gave for the work does, like a `Completion`.
#[must_use = "the process can end once the hold drops"]
pub fn hold_process() -> Option<ProcessHold> {
    // Under the lock that the idle decision is made under, so the decision either sees this hold
    // or came first, which this sees.
    let _pause = lock(&PAUSE);
    let is_ending =
        WENT_IDLE.load(SeqCst) || EXITED.load(SeqCst) || identity::get_launch() == Launch::Exit;
    (!is_ending).then(ProcessHold::new)
}

/// Keeps the process from ending through the idle handler until it drops; see [`hold_process`].
#[must_use = "the process can end once the hold drops"]
pub struct ProcessHold {
    _private: (),
}

impl ProcessHold {
    /// A hold for the crate's own work, which it takes even once the process is ending.
    pub(crate) fn new() -> Self {
        HOLDS.fetch_add(1, SeqCst);
        note_needed();
        Self { _private: () }
    }
}

impl Drop for ProcessHold {
    fn drop(&mut self) {
        // The last one going may leave the process with nothing to do.
        if HOLDS.fetch_sub(1, SeqCst) == 1 {
            queue_idle_check();
        }
    }
}

impl fmt::Debug for ProcessHold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessHold").finish_non_exhaustive()
    }
}

/// Says whether the app has notification work it couldn't finish yet. iOS, and Android with
/// Makepad, start the app again for it as `InteractionKind::ResumeWork`. Other Android toolkits
/// get no `ResumeWork`, so check for the work when the app starts. On desktop it keeps a
/// background launch alive, unless its idle handler runs already: for work that mustn't be cut
/// off, take a `hold_process` first, which says when it's too late.
pub fn set_has_pending_work(has_pending_work: bool) -> Result<()> {
    {
        // Under the lock that the idle decision is made under, so the decision sees this or came first.
        let _pause = lock(&PAUSE);
        HAS_PENDING_WORK.store(has_pending_work, SeqCst);
    }
    if has_pending_work {
        note_needed();
    }
    // Without notifications nothing can be resumed.
    if sys::ensure_available().is_ok() {
        dispatch::queue(|| {
            // Not the argument: racing calls can queue jobs in a different order than their stores.
            if let Err(error) = sys::set_has_pending_work(HAS_PENDING_WORK.load(SeqCst)) {
                log_error!("couldn't tell the OS about pending notification work: {error}");
            }
        })?;
    }
    if !has_pending_work {
        queue_idle_check();
    }
    Ok(())
}

/// Call it last as the app exits; it closes or hands off what can't outlive the process.
/// It waits at most 2 seconds.
pub fn on_app_exit() {
    if !sys::EXITS_WITH_UI || EXITED.swap(true, SeqCst) {
        return;
    }
    if dispatch::is_running() {
        interaction::with_routing_locked(|| {
            // Before the pause is queued, as `hands_clicks_on` says.
            PAUSED_FOR_GOOD.store(true, SeqCst);
            dispatch::submit(|| {
                pause(Pause::ForGood);
                schedule::stop();
            });
        });
        if !dispatch::flush(EXIT_FLUSH_TIMEOUT) {
            log_warn!("earlier notification calls hadn't reached the OS at exit");
        }
    }
    sys::run_exit_steps();
}

/// Whether `set_has_pending_work(true)` is in effect.
pub(crate) fn has_pending_work() -> bool {
    HAS_PENDING_WORK.load(SeqCst)
}

/// Starts watching a notification launch for idleness: now, since its interactions may have come
/// and gone before the launch was known to be for them (macOS), and again after the first wait.
pub(crate) fn watch_for_idle() {
    let _ = NOTIFICATION_LAUNCH_AT.set(Instant::now());
    // It waits for an interaction from now on.
    note_needed();
    dispatch::submit_after(FIRST_INTERACTION_WAIT, queue_idle_check);
    queue_idle_check();
}

/// Queues an idle check on the OS thread, unless one is queued already.
pub(crate) fn queue_idle_check() {
    if can_go_idle() && !IDLE_CHECK_QUEUED.swap(true, SeqCst) {
        dispatch::submit(check_idle);
    }
}

/// Says that something just started needing the process: a hold, an interaction, an open or
/// scheduled notification, pending work, a UI. Call it right after that, so an idle check that
/// looked meanwhile says no, since it may have missed it while seeing what it took over from go
/// (e.g. a click on the last open notification, which closes it). What needs the process queues
/// an idle check once it goes, which decides then.
pub(crate) fn note_needed() {
    NEEDED_GENERATION.fetch_add(1, SeqCst);
}

/// On Windows, in an app that called `register_app`, hands new clicks to the next launch until a UI
/// handler is set again, and on Windows and Linux makes later single-instance launches wait. A
/// dropping guard calls it under the routing lock.
pub(crate) fn pause_while_ui_gone() {
    if sys::EXITS_WITH_UI && sys::ensure_available().is_ok() {
        // Before the pause is queued, as `hands_clicks_on` says.
        PAUSED_WHILE_UI_GONE.store(true, SeqCst);
        dispatch::submit(|| pause(Pause::WhileUiGone));
    }
}

/// Whether new clicks (Windows) and single-instance hand-offs (Windows and Linux) go to the next
/// launch: from a UI handler's guard dropping until one is set again, and for good from
/// `on_app_exit`. Both raise it under the routing lock, just before they queue the pause that
/// stops clicks coming here, so it says so before that pause runs, and under that lock only once
/// the pause is queued.
#[cfg_attr(
    not(any(
        target_os = "windows",
        all(target_os = "linux", not(target_env = "ohos"))
    )),
    allow(dead_code)
)]
pub(crate) fn hands_clicks_on() -> bool {
    PAUSED_WHILE_UI_GONE.load(SeqCst) || PAUSED_FOR_GOOD.load(SeqCst)
}

/// Takes activations again once a UI is back.
pub(crate) fn resume_for_ui() {
    if PAUSED_WHILE_UI_GONE.swap(false, SeqCst) {
        dispatch::submit(|| resume(Pause::WhileUiGone));
    }
}

/// Once a UI handler is set: a launch that `set_quits_when_idle` ended may have had a UI all along,
/// whose handler only came after the idle handler ran, and which the toolkit kept. Then the
/// process takes activations again, as if it had never gone idle. Deciding under the lock means
/// an idle check that missed the UI handler has gone idle by then.
pub(crate) fn resume_after_idle() {
    dispatch::submit(|| {
        let mut pause = lock(&PAUSE);
        if EXITED.load(SeqCst) || !WENT_IDLE.swap(false, SeqCst) {
            return;
        }
        let was_paused = *pause != Pause::Running;
        *pause = Pause::Running;
        drop(pause);
        if was_paused {
            sys::resume_activations();
        }
    });
}

fn can_go_idle() -> bool {
    APP_ENDS_PROCESSES
        && IDLE_HANDLER.get().is_some()
        && quits_when_idle()
        && !interaction::was_ui_handler_set()
        && !WENT_IDLE.load(SeqCst)
        && !EXITED.load(SeqCst)
}

/// Whether this launch ends once nothing needs it: as the app last said, or else if the OS
/// started it for notification interactions.
fn quits_when_idle() -> bool {
    match QUITS_WHEN_IDLE.load(SeqCst) {
        QUITS => true,
        STAYS => false,
        _ => identity::get_launch() == Launch::Notification,
    }
}

/// Whether nothing needs the process, as long as nothing started needing it while this looked.
fn is_idle() -> bool {
    let generation = NEEDED_GENERATION.load(SeqCst);
    can_go_idle()
        && HOLDS.load(SeqCst) == 0
        && completion::get_pending_count() == 0
        && !has_pending_work()
        && !sys::has_notifications_needing_process()
        && !schedule::has_any_pending()
        // The OS may only say late why it started the process (macOS, once launch finishes).
        && !sys::is_launch_pending()
        // A notification launch first waits for the interaction it was started for.
        && (identity::get_launch() != Launch::Notification
            || interaction::has_any_arrived()
            || NOTIFICATION_LAUNCH_AT
                .get()
                .is_some_and(|at| at.elapsed() >= FIRST_INTERACTION_WAIT))
        && NEEDED_GENERATION.load(SeqCst) == generation
}

/// On the OS thread: pauses activations once idle, then checks again, so nothing slips in between.
fn check_idle() {
    IDLE_CHECK_QUEUED.store(false, SeqCst);
    if !is_idle() {
        return;
    }
    pause(Pause::ForIdleCheck);
    if !is_idle() {
        resume(Pause::ForIdleCheck);
        return;
    }
    // One last look right before the app's code runs, so an interaction queued meanwhile wins.
    callback::run(|| {
        // If activations resumed meanwhile, a check that runs after that decides instead.
        // Deciding under the lock means no resume can slip in before the exit pauses for good.
        let pause = lock(&PAUSE);
        if *pause == Pause::Running || WENT_IDLE.load(SeqCst) {
            return;
        }
        // The backend takes this look as it refuses activations, so none can slip in between.
        if !sys::close_activations_if(is_idle) {
            dispatch::submit(|| {
                resume(Pause::ForIdleCheck);
                queue_idle_check();
            });
            return;
        }
        WENT_IDLE.store(true, SeqCst);
        drop(pause);
        // The OS made a notification launch without a UI, so it ends here. One the app said ends
        // could have a UI whose handler isn't set yet, so it ends with the app's own exit.
        if identity::get_launch() == Launch::Notification {
            on_app_exit();
        }
        if let Some(on_idle) = IDLE_HANDLER.get() {
            on_idle();
        }
    });
}

fn pause(reason: Pause) {
    let is_stronger = {
        let mut pause = lock(&PAUSE);
        let is_stronger = reason > *pause;
        if is_stronger {
            *pause = reason;
        }
        is_stronger
    };
    if is_stronger {
        sys::pause_activations(reason);
    }
}

fn resume(reason: Pause) {
    let resumes = {
        let mut pause = lock(&PAUSE);
        let resumes = *pause == reason && !EXITED.load(SeqCst) && !WENT_IDLE.load(SeqCst);
        if resumes {
            *pause = Pause::Running;
        }
        resumes
    };
    if resumes {
        sys::resume_activations();
    }
}
