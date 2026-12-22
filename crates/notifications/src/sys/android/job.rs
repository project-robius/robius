//! The crate's two jobs: one through which Android starts the app again for work it couldn't
//! finish, and one that keeps the app running for work of its own.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc, Mutex,
    },
    time::Duration,
};

use jni::objects::JValue;
use robius_android_env::{JobHandle, RawJob};

use super::{
    call,
    completion::{CompletionInner, Expiry, Hold},
    with_java, ContextKind,
};
use crate::{
    completion::Completion,
    dispatch,
    interaction::{self, Interaction, InteractionKind},
    lifetime, lock, Result,
};

// The crate's JobScheduler job ids ("RNPW" and "RNAW"); apps mustn't use them for jobs of their own.
const PENDING_WORK_JOB_ID: i32 = 0x524E_5057;
const APP_WORK_JOB_ID: i32 = 0x524E_4157;

/// How long the app's own work can take before it gets a job. Android only stops an app that the
/// user left after a few seconds, and an app that asks for time whenever that happens is often
/// done right away.
const APP_WORK_JOB_DELAY: Duration = Duration::from_millis(500);

/// How many runs of the pending-work job this process holds; `JobScheduler.schedule` would stop a
/// running one.
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// The app's own work, which shares one job.
static APP_WORK: Mutex<AppWork> = Mutex::new(AppWork {
    holds: Vec::new(),
    job: AppWorkJob::None,
});

struct AppWork {
    /// What tells each hold that its time is up.
    holds: Vec<Arc<Expiry>>,
    job: AppWorkJob,
}

enum AppWorkJob {
    None,
    /// We're about to schedule it, or Android hasn't started it yet. If the work is done by then,
    /// it ends right away.
    Scheduled,
    Running(Box<dyn JobHandle>),
}

/// Has the toolkit's job service hand us our jobs.
pub(super) fn register_handlers() {
    let handlers: [(i32, fn(RawJob)); 2] = [
        (PENDING_WORK_JOB_ID, on_pending_work_job),
        (APP_WORK_JOB_ID, on_app_work_job),
    ];
    for (job_id, handler) in handlers {
        if !robius_android_env::register_job_handler(job_id, handler) {
            log_warn!("something else already handles job {job_id:#x}");
        }
    }
}

/// The toolkit's job service started the pending-work job, on the main thread.
fn on_pending_work_job(raw: RawJob) {
    RUNNING.fetch_add(1, SeqCst);
    let interaction = Interaction {
        notification_id: String::new(),
        kind: InteractionKind::ResumeWork,
        metadata: Vec::new(),
        activation_token: None,
    };
    let completion = Completion::new(CompletionInner::new(Hold::Job(raw.handle)));
    interaction::deliver(interaction, completion);
}

/// Ends a run of the job, asking for another one while pending work is still reported.
pub(super) fn finish(job: Box<dyn JobHandle>) {
    // First, so a `set_has_pending_work(true)` from here on schedules the job itself.
    RUNNING.fetch_sub(1, SeqCst);
    job.finish(lifetime::has_pending_work());
}

/// On the OS thread: schedules or cancels the job. A run this process holds instead finishes
/// with or without another run when its `Completion` is released.
pub(super) fn set_has_pending_work(has_pending_work: bool) -> Result<()> {
    if RUNNING.load(SeqCst) > 0 {
        return Ok(());
    }
    set_job(PENDING_WORK_JOB_ID, has_pending_work, true)
}

/// Takes a share in the job that keeps the app running for its own work, scheduling it if needed.
pub(crate) fn begin_work() -> CompletionInner {
    let inner = CompletionInner::new(Hold::AppWork);
    let mut work = lock(&APP_WORK);
    work.holds.push(inner.expiry());
    if matches!(work.job, AppWorkJob::None) {
        work.job = AppWorkJob::Scheduled;
        dispatch::submit_after(APP_WORK_JOB_DELAY, schedule_app_work_job);
    }
    inner
}

/// On the OS thread: schedules the job for the app's own work, unless that's done by now.
fn schedule_app_work_job() {
    {
        let mut work = lock(&APP_WORK);
        if work.holds.is_empty() {
            work.job = AppWorkJob::None;
            return;
        }
    }
    if let Err(error) = set_job(APP_WORK_JOB_ID, true, false) {
        log_error!("couldn't get time for the app's own work: {error}");
        // The next work tries again.
        lock(&APP_WORK).job = AppWorkJob::None;
    }
}

/// Gives up the share that `expiry` belongs to, and ends the job with the last one.
pub(super) fn end_app_work(expiry: &Arc<Expiry>) {
    let mut work = lock(&APP_WORK);
    work.holds.retain(|hold| !Arc::ptr_eq(hold, expiry));
    if work.holds.is_empty() && matches!(work.job, AppWorkJob::Running(_)) {
        if let AppWorkJob::Running(job) = std::mem::replace(&mut work.job, AppWorkJob::None) {
            job.finish(false);
        }
    }
}

/// The toolkit's job service started the job for the app's own work, on the main thread.
fn on_app_work_job(raw: RawJob) {
    // Outside the lock, since it runs right away if Android stopped the job already.
    raw.handle.on_stopping(Box::new(on_app_work_job_stopping));
    let mut work = lock(&APP_WORK);
    if work.holds.is_empty() {
        // The work is done already, or was that of a process that's gone.
        work.job = AppWorkJob::None;
        raw.handle.finish(false);
    } else {
        work.job = AppWorkJob::Running(raw.handle);
    }
}

/// Android takes the time back, on the main thread.
fn on_app_work_job_stopping() {
    let holds = {
        let mut work = lock(&APP_WORK);
        work.job = AppWorkJob::None;
        // Android would run it again, but there's nothing left for it to hold.
        dispatch::submit(|| {
            if let Err(error) = set_job(APP_WORK_JOB_ID, false, false) {
                log_error!("couldn't cancel the job for the app's own work: {error}");
            }
        });
        std::mem::take(&mut work.holds)
    };
    for expiry in holds {
        expiry.expire();
    }
}

/// On the OS thread: schedules the job to run as soon as it can, or cancels it. One that
/// `resumes_app` waits for a network, and still runs after a reboot.
fn set_job(job_id: i32, is_scheduled: bool, resumes_app: bool) -> Result<()> {
    with_java(ContextKind::Application, |env, context, class| {
        call(
            env,
            class,
            "setJob",
            "(Landroid/content/Context;IZZ)V",
            &[
                JValue::Object(context),
                JValue::Int(job_id),
                JValue::Bool(u8::from(is_scheduled)),
                JValue::Bool(u8::from(resumes_app)),
            ],
        )
        .map(drop)
    })
}
