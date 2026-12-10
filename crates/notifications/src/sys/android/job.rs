//! The pending-work job, through which Android starts the app again for work it couldn't finish.

use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use jni::objects::JValue;
use robius_android_env::{JobHandle, RawJob};

use super::{
    call,
    completion::{CompletionInner, Hold},
    with_java, ContextKind,
};
use crate::{
    completion::Completion,
    interaction::{self, Interaction, InteractionKind},
    lifetime, Result,
};

/// The crate's JobScheduler job id ("RNPW"); apps mustn't use it for jobs of their own.
pub(super) const PENDING_WORK_JOB_ID: i32 = 0x524E_5057;

/// How many runs of the job this process holds; `JobScheduler.schedule` would stop a running one.
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// The toolkit's job service started our job, on the main thread.
pub(super) fn on_job(raw: RawJob) {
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
    with_java(ContextKind::Application, |env, context, class| {
        call(
            env,
            class,
            "setPendingWork",
            "(Landroid/content/Context;IZ)V",
            &[
                JValue::Object(context),
                JValue::Int(PENDING_WORK_JOB_ID),
                JValue::Bool(u8::from(has_pending_work)),
            ],
        )
        .map(drop)
    })
}
