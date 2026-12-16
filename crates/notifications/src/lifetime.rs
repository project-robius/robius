//! When a process the OS started for notifications can end, and what the crate does at exit.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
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

type IdleHandler = Box<dyn Fn() + Send + Sync>;

static IDLE_HANDLER: OnceLock<IdleHandler> = OnceLock::new();
static NOTIFICATION_LAUNCH_AT: OnceLock<Instant> = OnceLock::new();
static HAS_PENDING_WORK: AtomicBool = AtomicBool::new(false);
static IDLE_CHECK_QUEUED: AtomicBool = AtomicBool::new(false);
static WENT_IDLE: AtomicBool = AtomicBool::new(false);
static EXITED: AtomicBool = AtomicBool::new(false);
static PAUSED_WHILE_UI_GONE: AtomicBool = AtomicBool::new(false);
static PAUSED_FOR_GOOD: AtomicBool = AtomicBool::new(false);
// Only the OS thread changes this.
static PAUSE: Mutex<Pause> = Mutex::new(Pause::Running);

/// Why activations are paused, weakest first: a stronger reason replaces a weaker one.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Pause {
    Running,
    ForIdleCheck,
    WhileUiGone,
    ForGood,
}

/// Runs `on_idle` once on the callback thread when a process the OS started only for notification
/// interactions has nothing left to do; the app ends the process there.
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

/// Says whether the app has notification work it couldn't finish yet. iOS, and Android with
/// Makepad, start the app again for it as `InteractionKind::ResumeWork`. Other Android toolkits
/// get no `ResumeWork`, so check for the work when the app starts. On desktop it keeps a
/// background launch alive.
pub fn set_has_pending_work(has_pending_work: bool) -> Result<()> {
    HAS_PENDING_WORK.store(has_pending_work, SeqCst);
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
    dispatch::submit_after(FIRST_INTERACTION_WAIT, queue_idle_check);
    queue_idle_check();
}

/// Queues an idle check on the OS thread, unless one is queued already.
pub(crate) fn queue_idle_check() {
    if can_go_idle() && !IDLE_CHECK_QUEUED.swap(true, SeqCst) {
        dispatch::submit(check_idle);
    }
}

/// On Windows, in an app that called `register_app`, hands new clicks to the next launch until a UI
/// handler is set again. A dropping guard calls it under the routing lock.
pub(crate) fn pause_while_ui_gone() {
    if sys::EXITS_WITH_UI && sys::ensure_available().is_ok() {
        // Before the pause is queued, as `hands_clicks_on` says.
        PAUSED_WHILE_UI_GONE.store(true, SeqCst);
        dispatch::submit(|| pause(Pause::WhileUiGone));
    }
}

/// Whether new clicks go to the next launch (Windows): from a UI handler's guard dropping until
/// one is set again, and for good from `on_app_exit`. Both raise it under the routing lock, just
/// before they queue the pause that stops clicks coming here, so it says so before that pause
/// runs, and under that lock only once the pause is queued.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn hands_clicks_on() -> bool {
    PAUSED_WHILE_UI_GONE.load(SeqCst) || PAUSED_FOR_GOOD.load(SeqCst)
}

/// Takes activations again once a UI is back.
pub(crate) fn resume_for_ui() {
    if PAUSED_WHILE_UI_GONE.swap(false, SeqCst) {
        dispatch::submit(|| resume(Pause::WhileUiGone));
    }
}

fn can_go_idle() -> bool {
    IDLE_HANDLER.get().is_some()
        && identity::get_launch() == Launch::Notification
        && !interaction::was_ui_handler_set()
        && !WENT_IDLE.load(SeqCst)
        && !EXITED.load(SeqCst)
}

fn is_idle() -> bool {
    can_go_idle()
        && completion::get_pending_count() == 0
        && !has_pending_work()
        && (interaction::has_any_arrived()
            || NOTIFICATION_LAUNCH_AT
                .get()
                .is_some_and(|at| at.elapsed() >= FIRST_INTERACTION_WAIT))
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
        on_app_exit();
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
