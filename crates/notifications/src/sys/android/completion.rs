//! What a `Completion` holds on Android, and the unfinished notice it shows if that runs out first.

use std::sync::{Arc, Mutex};

use jni::{
    objects::{GlobalRef, JClass, JValue},
    JNIEnv,
};
use robius_android_env::{JobHandle, KeepAliveHandle};

use super::{
    build_optional_string, call, class, job, prepare_post, take_exception, with_java, ContextKind,
};
use crate::{lazy_thread::run_caught, lock, notification::NotificationOptions};

/// What a `Completion` holds here; dropping it releases the hold.
pub(crate) struct CompletionInner {
    hold: Option<Hold>,
    expiry: Arc<Expiry>,
}

/// What keeps the process going while the app works on an interaction.
pub(super) enum Hold {
    /// Nothing: a tap, or a delivery from our own activity watcher.
    None,
    /// The toolkit receiver's keep-alive.
    KeepAlive(Box<dyn KeepAliveHandle>),
    /// The pending-work job this process runs.
    Job(Box<dyn JobHandle>),
    /// A share in the job for the app's own work, which ends with the last one.
    AppWork,
    /// Our runtime receiver's broadcast: a fallback-mode button's, or the scheduling alarm's.
    Broadcast(GlobalRef),
}

impl Default for CompletionInner {
    fn default() -> Self {
        Self::new(Hold::None)
    }
}

impl CompletionInner {
    pub(super) fn new(hold: Hold) -> Self {
        let expiry = Arc::<Expiry>::default();
        let on_expiring = {
            let expiry = expiry.clone();
            Box::new(move || expiry.expire())
        };
        match &hold {
            Hold::KeepAlive(keep_alive) => keep_alive.on_expiring(on_expiring),
            Hold::Job(job) => job.on_stopping(on_expiring),
            // The job they share tells each of them.
            Hold::AppWork => {}
            Hold::None | Hold::Broadcast(_) => {}
        }
        Self {
            hold: Some(hold),
            expiry,
        }
    }

    /// Holds a fallback-mode broadcast, which Java tells us is running out through a callback.
    pub(super) fn for_broadcast(
        env: &mut JNIEnv<'_>,
        class: &JClass<'_>,
        broadcast: GlobalRef,
    ) -> Self {
        let expiry = Arc::<Expiry>::default();
        let on_expiring = {
            let expiry = expiry.clone();
            class::into_java_callback(Box::new(move || expiry.expire()))
        };
        let is_kept = env
            .call_static_method(
                class,
                "holdOnExpiring",
                "(Ljava/lang/Object;J)Z",
                &[
                    JValue::Object(broadcast.as_obj()),
                    JValue::Long(on_expiring),
                ],
            )
            .and_then(|kept| kept.z())
            .unwrap_or(false);
        if !is_kept {
            if let Some(error) = take_exception(env) {
                log_error!("couldn't watch a notification broadcast's time: {error}");
            }
            // SAFETY: Java didn't keep it, so it's still ours.
            drop(unsafe { class::take_java_callback(on_expiring) });
        }
        Self {
            hold: Some(Hold::Broadcast(broadcast)),
            expiry,
        }
    }

    pub(super) fn expiry(&self) -> Arc<Expiry> {
        self.expiry.clone()
    }

    pub(crate) fn has_expired(&self) -> bool {
        lock(&self.expiry.0).has_expired
    }

    pub(crate) fn on_expiring(&self, f: Box<dyn FnOnce() + Send>) {
        let mut state = lock(&self.expiry.0);
        if state.has_expired {
            drop(state);
            run_caught(f);
        } else {
            state.on_expiring.push(f);
        }
    }

    /// On the OS thread: builds `notice` now, so the OS taking the time back only has to queue it.
    pub(crate) fn set_unfinished_notice(&self, notice: NotificationOptions) {
        let built = with_java(ContextKind::Application, |env, context, class| {
            let post = prepare_post(env, class, context, &notice, false)?;
            Ok(env.new_global_ref(post)?)
        });
        let post = match built {
            Ok(post) => post,
            Err(error) => {
                log_error!("couldn't prepare an unfinished notice: {error}");
                // An earlier notice was replaced all the same, so it mustn't show any more.
                lock(&self.expiry.0).notice = None;
                return;
            }
        };
        // Its body's first line, which Android shows as the status line of the notification the
        // interaction came from.
        let status = notice
            .display_body()
            .or(notice.display_title())
            .and_then(|text| text.lines().next())
            .unwrap_or_default()
            .to_owned();
        let mut state = lock(&self.expiry.0);
        if state.is_done {
            return;
        }
        if !state.has_expired {
            state.notice = Some(Notice { post, status });
            return;
        }
        // The time is up already.
        let id = state.notification_id.clone();
        drop(state);
        show_notice(id, Notice { post, status });
    }

    /// On the OS thread, which is attached to Java, so the notice can go right away.
    pub(crate) fn clear_unfinished_notice(&self) {
        lock(&self.expiry.0).notice = None;
    }

    /// Runs on whatever thread drops the `Completion`, which may not be attached to Java, so the
    /// notice itself is dropped later, with the hold.
    pub(crate) fn stop_unfinished_notice(&self) {
        lock(&self.expiry.0).is_done = true;
    }
}

impl Drop for CompletionInner {
    fn drop(&mut self) {
        // A notice that hasn't shown has no reason to any more.
        lock(&self.expiry.0).notice = None;
        match self.hold.take() {
            Some(Hold::Job(job)) => job::finish(job),
            Some(Hold::AppWork) => job::end_app_work(&self.expiry),
            // Finishes the broadcast, and frees the expiry callback Java didn't run.
            Some(Hold::Broadcast(broadcast)) => {
                let finished = with_java(ContextKind::Application, |env, _, class| {
                    Ok(call(
                        env,
                        class,
                        "finishHold",
                        "(Ljava/lang/Object;)J",
                        &[JValue::Object(broadcast.as_obj())],
                    )?
                    .j()?)
                });
                match finished {
                    // SAFETY: Java hands it back once, without having run it.
                    Ok(on_expiring) if on_expiring != 0 => {
                        drop(unsafe { class::take_java_callback(on_expiring) })
                    }
                    Ok(_) => {}
                    // Java's own deadline finishes it, and frees the callback by running it.
                    Err(error) => log_error!("couldn't finish a notification broadcast: {error}"),
                }
            }
            // Dropping the toolkit's keep-alive lets the process go.
            Some(Hold::KeepAlive(_) | Hold::None) | None => {}
        }
    }
}

/// The unfinished notice, shared with the OS's expiry callback.
#[derive(Default)]
pub(super) struct Expiry(Mutex<ExpiryState>);

#[derive(Default)]
struct ExpiryState {
    /// The notification the interaction came from, once its intent was read.
    notification_id: Option<String>,
    notice: Option<Notice>,
    /// What runs once the OS takes the time back.
    on_expiring: Vec<Box<dyn FnOnce() + Send>>,
    has_expired: bool,
    /// The app dropped its `Completion`, so the notice mustn't show any more.
    is_done: bool,
}

/// A notice built ahead of time, and its status line.
struct Notice {
    post: GlobalRef,
    status: String,
}

impl Expiry {
    pub(super) fn set_notification_id(&self, id: &str) {
        if !id.is_empty() {
            lock(&self.0).notification_id = Some(id.to_owned());
        }
    }

    /// The OS is taking the app's time back: the notice shows, if one is waiting, and then the
    /// app's own callbacks run. This runs on the main thread, so it only queues what the OS thread
    /// built.
    pub(super) fn expire(&self) {
        let (id, notice, on_expiring) = {
            let mut state = lock(&self.0);
            if state.is_done || state.has_expired {
                return;
            }
            state.has_expired = true;
            (
                state.notification_id.clone(),
                state.notice.take(),
                std::mem::take(&mut state.on_expiring),
            )
        };
        if let Some(notice) = notice {
            show_notice(id, notice);
        }
        for f in on_expiring {
            run_caught(f);
        }
    }
}

/// Queues the notice, as the status line of notification `id` where that one is showing.
fn show_notice(id: Option<String>, notice: Notice) {
    let shown = with_java(ContextKind::Application, |env, _, class| {
        let id = build_optional_string(env, id.as_deref())?;
        let status = env.new_string(&notice.status)?;
        call(
            env,
            class,
            "postUnfinished",
            "(Ljava/lang/String;Ljava/lang/String;Lrobius/notifications/Post;)V",
            &[
                JValue::Object(&id),
                JValue::Object(&status),
                JValue::Object(notice.post.as_obj()),
            ],
        )
        .map(drop)
    });
    if let Err(error) = shown {
        log_error!("couldn't show an unfinished notice: {error}");
    }
}
