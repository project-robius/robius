//! The Android backend. Java helpers, in a dex the crate loads from memory, build and post the
//! notifications. Interactions come back through the UI toolkit's manifest components, or through
//! the launcher activity and a receiver registered at runtime where the toolkit has none.

mod class;
mod completion;
mod intent;
mod job;

use std::{collections::HashMap, path::Path, time::SystemTime};

use jni::{
    objects::{GlobalRef, JIntArray, JObject, JObjectArray, JString, JValue, JValueOwned},
    sys::{jint, jlong},
    JNIEnv,
};

pub(crate) use self::completion::CompletionInner;
use super::Scheduling;
use crate::{
    callback::Callback,
    dispatch,
    identity::{AppIdentity, Launch},
    lifetime::Pause,
    notification::{scale_progress, ActionKind, NotificationOptions},
    show::ReplyUpdateOptions,
    Error, LockScreenVisibility, NotificationSettings, PermissionOptions, Progress, Result,
    SemanticAction, SettingsScope, Sound, Urgency,
};

pub(crate) const SUPPORTED: bool = true;
/// The crate's scheduler fires `scheduled_time`, woken by an alarm, so `show` never sees one.
pub(crate) const SCHEDULING: Scheduling = Scheduling::InProcess;
pub(crate) const EXITS_WITH_UI: bool = false;
pub(crate) const OPENS_SETTINGS: bool = true;

/// Local references a call makes are freed when its frame pops; this only sizes the frame up front.
const LOCAL_FRAME_CAPACITY: i32 = 64;

// These must be kept in sync with `Notifications.java`.
const FLAG_SILENT: jint = 1;
const FLAG_BYPASS_DND: jint = 1 << 1;
const FLAG_ALERTS_ONCE: jint = 1 << 2;
const FLAG_REPLACES_ONLY: jint = 1 << 3;
const FLAG_REPORTS_DISMISSAL: jint = 1 << 4;
const FLAG_PERSISTENT: jint = 1 << 5;
const FLAG_GROUP_CONVERSATION: jint = 1 << 6;
const FLAG_NO_SUGGESTED_ACTIONS: jint = 1 << 7;
// These must be kept in sync with `Interactions.java`.
const ACTION_KIND_BUTTON: jint = 0;
const ACTION_KIND_REPLY: jint = 1;
const ACTION_FLAG_FOREGROUND: jint = 1;
const ACTION_FLAG_AUTHENTICATION_REQUIRED: jint = 1 << 1;

const PREPARE_SIGNATURE: &str = concat!(
    "(Landroid/content/Context;Ljava/lang/String;",
    // Title, body, subtitle.
    "Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;",
    // Channel, urgency, flags, group, image.
    "[Ljava/lang/String;IILjava/lang/String;Ljava/lang/String;",
    // Conversation, then the messages' sender ids, names, icons, texts, timestamps and images.
    "[Ljava/lang/String;",
    "[Ljava/lang/String;[Ljava/lang/String;[Ljava/lang/String;[Ljava/lang/String;[J",
    "[Ljava/lang/String;",
    // Progress and its generation, when, timeout, visibility.
    "IIJJJI",
    // Metadata keys and values.
    "[Ljava/lang/String;[Ljava/lang/String;",
    // Action ids, titles, placeholders, kinds, flags and semantic actions.
    "[Ljava/lang/String;[Ljava/lang/String;[Ljava/lang/String;[I[I[I",
    ")Lrobius/notifications/Post;",
);
/// The post, and the `ShowCallback` Java answers once it's out or failed, or 0.
const POST_SIGNATURE: &str = "(Lrobius/notifications/Post;J)V";
const ENABLED_SIGNATURE: &str = "(Landroid/content/Context;)Z";

pub(crate) fn get_unavailable_error() -> Option<Error> {
    None
}

/// Android's own messaging apps keep a conversation in one MessagingStyle notification.
pub(crate) fn splits_messages() -> bool {
    false
}

/// Keeps the status icon. Android names the app by its package, so the rest goes unused.
pub(crate) fn register_app(identity: &AppIdentity) -> Result<Launch> {
    if let Some(png) = identity.status_icon {
        class::set_status_icon(png);
    }
    Ok(Launch::Normal)
}

/// Routes the toolkit's intents and jobs to us, which costs nothing at process start, and queues
/// the rest of the setup on the OS thread.
pub(crate) fn init_interaction_listener() -> Result<()> {
    if !robius_android_env::register_intent_handler(intent::ACTION_INTERACTION, intent::on_intent) {
        log_warn!(
            "something else already handles {} intents",
            intent::ACTION_INTERACTION
        );
    }
    if !robius_android_env::register_job_handler(job::PENDING_WORK_JOB_ID, job::on_job) {
        log_warn!(
            "something else already handles job {:#x}",
            job::PENDING_WORK_JOB_ID
        );
    }
    dispatch::submit(|| {
        // In fallback mode, a tap may have started the activity before we were listening.
        let checked = with_java(ContextKind::Activity, |env, activity, class| {
            call(
                env,
                class,
                "checkCurrentActivity",
                "(Landroid/content/Context;)V",
                &[JValue::Object(activity)],
            )
            .map(drop)
        });
        // Without an activity there's no tap to check, but the setup still has to happen.
        if checked.is_err() {
            if let Err(error) = with_java(ContextKind::Application, |_, _, _| Ok(())) {
                log_error!("couldn't set up notifications: {error}");
            }
        }
    });
    Ok(())
}

pub(crate) fn run_exit_steps() {}

/// Android keeps the app's notifications after its process ends, and starts it for them.
pub(crate) fn has_notifications_needing_process() -> bool {
    false
}

/// Attaches the OS thread to the JVM for good.
pub(crate) fn init_os_thread() {
    let _ = robius_android_env::with_application_context(|_, _| ());
}

pub(crate) fn show(options: &NotificationOptions) -> Result<()> {
    show_then(options, &mut None)
}

/// Like `show`, and Java takes `on_shown` once the post is queued. It answers once the post went
/// out or had nothing to replace, with the answer of a later post merged into it while it waited,
/// and with `Ok` if a cancel took it back first, since the show itself was fine. A post that fails
/// at its turn counts as a close, so a show with progress hands Java a `ShowCallback` even without
/// `on_shown`.
pub(crate) fn show_then(
    options: &NotificationOptions,
    on_shown: &mut Option<Callback<()>>,
) -> Result<()> {
    // An image that can't be read is the app's to hear about, even while notifications are off.
    get_readable_image(options.image.as_deref())?;
    with_java(ContextKind::Application, |env, context, class| {
        if !call(
            env,
            class,
            "areNotificationsEnabled",
            ENABLED_SIGNATURE,
            &[JValue::Object(context)],
        )?
        .z()?
        {
            return Err(Error::PermissionDenied);
        }
        let post = prepare_post(env, class, context, options, false)?;
        let callback = if on_shown.is_some() || options.progress_generation != 0 {
            let callback = ShowCallback {
                on_shown: on_shown.take(),
                id: options.id.clone(),
                progress_generation: options.progress_generation,
            };
            Box::into_raw(Box::new(callback)) as usize as jlong
        } else {
            0
        };
        let posted = call(
            env,
            class,
            "post",
            POST_SIGNATURE,
            &[JValue::Object(&post), JValue::Long(callback)],
        );
        if posted.is_err() && callback != 0 {
            // SAFETY: Java takes it as its last step, so one that threw never kept it.
            let callback = *unsafe { Box::from_raw(callback as usize as *mut ShowCallback) };
            // Only `on_shown` goes back, since the caller handles a failed show's progress.
            *on_shown = callback.on_shown;
        }
        posted.map(drop)
    })
}

/// What Java answers once a show's post went out or failed: the app's `on_shown`, and the showing
/// whose progress a failure closes.
struct ShowCallback {
    on_shown: Option<Callback<()>>,
    id: String,
    /// 0 without progress.
    progress_generation: u64,
}

/// A show only queues its post, so one that failed never reaches the OS.
pub(crate) fn show_may_have_happened() -> bool {
    false
}

/// Re-posts it with the new progress, only if it's still showing or queued.
pub(crate) fn update_progress(options: &NotificationOptions) -> Result<()> {
    with_java(ContextKind::Application, |env, context, class| {
        let post = prepare_post(env, class, context, options, true)?;
        // An update that fails doesn't count as a close, so it hands Java no `ShowCallback`.
        call(
            env,
            class,
            "post",
            POST_SIGNATURE,
            &[JValue::Object(&post), JValue::Long(0)],
        )
        .map(drop)
    })
}

pub(crate) fn cancel(id: &str) -> Result<()> {
    with_java(ContextKind::Application, |env, _, class| {
        let id = env.new_string(id)?;
        call(
            env,
            class,
            "cancel",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&id)],
        )
        .map(drop)
    })
}

pub(crate) fn cancel_all() -> Result<()> {
    with_java(ContextKind::Application, |env, context, class| {
        call(
            env,
            class,
            "cancelAll",
            "(Landroid/content/Context;)V",
            &[JValue::Object(context)],
        )
        .map(drop)
    })
}

pub(crate) fn remove_conversation(conversation_id: &str) -> Result<()> {
    with_java(ContextKind::Application, |env, _, class| {
        let conversation_id = env.new_string(conversation_id)?;
        call(
            env,
            class,
            "removeConversation",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&conversation_id)],
        )
        .map(drop)
    })
}

pub(crate) fn remove_all_conversations() -> Result<()> {
    with_java(ContextKind::Application, |env, _, class| {
        call(
            env,
            class,
            "removeConversation",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&JObject::null())],
        )
        .map(drop)
    })
}

/// Puts the reply and status on the notification, or shows the notice when it isn't showing.
/// `is_sent` changes nothing more here, since the notification keeps the reply.
pub(crate) fn update_after_reply(id: &str, update: ReplyUpdateOptions) -> Result<()> {
    with_java(ContextKind::Application, |env, context, class| {
        let notice = match &update.notice {
            Some(notice) => prepare_post(env, class, context, notice, false)?,
            None => JObject::null(),
        };
        let id = env.new_string(id)?;
        let reply = build_optional_string(env, update.reply.as_deref())?;
        let status = build_optional_string(env, update.status.as_deref())?;
        call(
            env,
            class,
            "updateAfterReply",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Lrobius/notifications/Post;)V",
            &[
                JValue::Object(&id),
                JValue::Object(&reply),
                JValue::Object(&status),
                JValue::Object(&notice),
            ],
        )
        .map(drop)
    })
}

/// Launchers count notifications themselves on Android.
pub(crate) fn set_app_badge(_count: u32) -> Result<()> {
    Ok(())
}

pub(crate) fn set_has_pending_work(has_pending_work: bool) -> Result<()> {
    job::set_has_pending_work(has_pending_work)
}

pub(crate) fn request_permission(options: PermissionOptions, callback: Callback<bool>) {
    // Android has no quiet delivery to ask for, so a provisional request just reports the state.
    if options.provisional {
        callback.send(are_notifications_enabled());
        return;
    }
    let callback = Box::into_raw(Box::new(callback));
    let asked = with_java(ContextKind::Activity, |env, activity, class| {
        call(
            env,
            class,
            "requestPermission",
            "(Landroid/content/Context;J)V",
            &[
                JValue::Object(activity),
                JValue::Long(callback as usize as jlong),
            ],
        )
        .map(drop)
    });
    if let Err(error) = asked {
        // SAFETY: Java never got the pointer, so it's still ours.
        let callback = unsafe { Box::from_raw(callback) };
        // Without an activity to ask from, the standing state is the answer.
        callback.send(are_notifications_enabled().map_err(|_| error));
    }
}

pub(crate) fn get_notification_settings(
    scope: SettingsScope,
    callback: Callback<NotificationSettings>,
) {
    let (channel_id, conversation_id) = get_scope_ids(&scope);
    callback.send(with_java(
        ContextKind::Application,
        |env, context, class| {
            let channel_id = build_optional_string(env, channel_id)?;
            let conversation_id = build_optional_string(env, conversation_id)?;
            let array = call(
                env,
                class,
                "getNotificationSettings",
                "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)[I",
                &[
                    JValue::Object(context),
                    JValue::Object(&channel_id),
                    JValue::Object(&conversation_id),
                ],
            )?
            .l()?;
            // {enabled, urgency, sound, badge, customized, priority}, -1 being unknown; kept in
            // sync with `Notifications.java`.
            let mut values: [jint; 6] = [-1; 6];
            env.get_int_array_region(JIntArray::from(array), 0, &mut values)?;
            Ok(NotificationSettings {
                enabled: values[0] == 1,
                urgency: match values[1] {
                    0 => Some(Urgency::Low),
                    1 => Some(Urgency::Normal),
                    2 => Some(Urgency::High),
                    _ => None,
                },
                sound_enabled: map_setting(values[2]),
                badge_enabled: map_setting(values[3]),
                customized_by_user: map_setting(values[4]),
                priority_conversation: map_setting(values[5]),
            })
        },
    ));
}

pub(crate) fn open_notification_settings(scope: SettingsScope) -> Result<()> {
    let (channel_id, conversation_id) = get_scope_ids(&scope);
    with_java(ContextKind::Application, |env, context, class| {
        let channel_id = build_optional_string(env, channel_id)?;
        let conversation_id = build_optional_string(env, conversation_id)?;
        call(
            env,
            class,
            "openSettings",
            "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)V",
            &[
                JValue::Object(context),
                JValue::Object(&channel_id),
                JValue::Object(&conversation_id),
            ],
        )
        .map(drop)
    })
}

/// Read behind the post queue, so the posts and cancels made before it count.
pub(crate) fn get_active_notification_ids(callback: Callback<Vec<String>>) {
    run_after_os_effects(Box::new(move || {
        callback.send(with_java(ContextKind::Application, |env, _, class| {
            let ids = call(
                env,
                class,
                "getActiveNotificationIds",
                "()[Ljava/lang/String;",
                &[],
            )?
            .l()?;
            read_strings(env, &ids)
        }))
    }));
}

pub(crate) fn unregister_app(_identity: &AppIdentity) -> Result<()> {
    Ok(())
}

pub(crate) fn pause_activations(_reason: Pause) {}

pub(crate) fn resume_activations() {}

pub(crate) fn close_activations_if(is_idle: impl FnOnce() -> bool) -> bool {
    is_idle()
}

/// Runs `then` once the post queue has handed everything queued before it to Android.
pub(crate) fn run_after_os_effects(then: Box<dyn FnOnce() + Send>) {
    let callback = class::into_java_callback(then);
    let queued = with_java(ContextKind::Application, |env, _, class| {
        call(
            env,
            class,
            "runAfterQueued",
            "(J)V",
            &[JValue::Long(callback)],
        )
        .map(drop)
    });
    if let Err(error) = queued {
        log_warn!("couldn't queue behind the notification posts, so going on at once: {error}");
        // SAFETY: Java never got it, so it's still ours to run.
        let then = unsafe { class::take_java_callback(callback) };
        then();
    }
}

/// A show fails while the user has turned the app's notifications off.
pub(crate) fn check_available() -> Result<()> {
    if are_notifications_enabled()? {
        Ok(())
    } else {
        Err(Error::PermissionDenied)
    }
}

/// An alarm wakes the scheduler, even from Doze, as long as the process lives.
pub(crate) fn wake_at(deadline: SystemTime) -> Result<()> {
    with_java(ContextKind::Application, |env, context, class| {
        call(
            env,
            class,
            "wakeAt",
            "(Landroid/content/Context;J)V",
            &[
                JValue::Object(context),
                JValue::Long(to_epoch_millis(deadline)),
            ],
        )
        .map(drop)
    })
}

pub(crate) fn cancel_wake() {
    let cancelled = with_java(ContextKind::Application, |env, context, class| {
        call(
            env,
            class,
            "cancelWake",
            "(Landroid/content/Context;)V",
            &[JValue::Object(context)],
        )
        .map(drop)
    });
    if let Err(error) = cancelled {
        log_warn!("couldn't cancel the notification alarm: {error}");
    }
}

/// Which context a call needs: most work with the Application's, a few need the current Activity.
#[derive(Clone, Copy)]
enum ContextKind {
    Application,
    Activity,
}

/// Runs `f` with the JNI env, a context and the `Notifications` class, in a local frame. A Java
/// exception `f` leaves behind becomes the error, after its stack trace went to logcat.
fn with_java<T>(
    kind: ContextKind,
    f: impl FnOnce(&mut JNIEnv<'_>, &JObject<'_>, &GlobalRef) -> Result<T>,
) -> Result<T> {
    let result = match kind {
        ContextKind::Application => {
            robius_android_env::with_application_context(|env, context| run_java(env, context, f))
        }
        ContextKind::Activity => {
            robius_android_env::with_activity(|env, activity| run_java(env, activity, f))
        }
    };
    result.map_err(|error| Error::Platform(format!("couldn't reach Android: {error}")))?
}

fn run_java<T>(
    env: &mut JNIEnv<'_>,
    context: &JObject<'_>,
    f: impl FnOnce(&mut JNIEnv<'_>, &JObject<'_>, &GlobalRef) -> Result<T>,
) -> Result<T> {
    let result = env.with_local_frame(LOCAL_FRAME_CAPACITY, |env| {
        let result =
            class::get_notifications_class(env, context).and_then(|class| f(env, context, class));
        take_exception(env).map_or(result, Err)
    });
    // A frame that couldn't be pushed leaves its OutOfMemoryError pending, which would make us
    // refuse every later call on this thread.
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
    result
}

/// Takes a pending Java exception as an error with its message, after logging its stack trace.
fn take_exception(env: &mut JNIEnv<'_>) -> Option<Error> {
    if !env.exception_check().unwrap_or(false) {
        return None;
    }
    let throwable = env.exception_occurred().ok();
    // Prints the stack trace to logcat; ART leaves the exception pending, so it's cleared after.
    let _ = env.exception_describe();
    let _ = env.exception_clear();
    let message = throwable
        .filter(|throwable| !throwable.is_null())
        .and_then(|throwable| {
            let message = env
                .call_method(&throwable, "toString", "()Ljava/lang/String;", &[])
                .and_then(|message| message.l())
                .ok()?;
            read_string(env, &message).ok().flatten()
        });
    // `toString` can throw too.
    let _ = env.exception_clear();
    Some(Error::Platform(
        message.unwrap_or_else(|| "a Java call threw".to_owned()),
    ))
}

/// Calls static `method` of `Notifications`.
fn call<'local>(
    env: &mut JNIEnv<'local>,
    class: &GlobalRef,
    method: &str,
    signature: &str,
    args: &[JValue<'_, '_>],
) -> Result<JValueOwned<'local>> {
    Ok(env.call_static_method(class, method, signature, args)?)
}

fn are_notifications_enabled() -> Result<bool> {
    with_java(ContextKind::Application, |env, context, class| {
        Ok(call(
            env,
            class,
            "areNotificationsEnabled",
            ENABLED_SIGNATURE,
            &[JValue::Object(context)],
        )?
        .z()?)
    })
}

/// Builds `options` into a Java `Post` for the queue. An update only replaces what's still showing.
fn prepare_post<'local>(
    env: &mut JNIEnv<'local>,
    class: &GlobalRef,
    context: &JObject<'_>,
    options: &NotificationOptions,
    is_update: bool,
) -> Result<JObject<'local>> {
    // An explicit channel's importance wins over the notification's urgency.
    let urgency = options
        .channel
        .as_ref()
        .map_or(options.urgency.unwrap_or_default(), |channel| {
            channel.importance
        });
    // The urgency codes of `Notifications.java`, which index its default channels.
    let urgency: jint = match urgency {
        Urgency::Low => 0,
        Urgency::Normal => 1,
        Urgency::High => 2,
        Urgency::Critical => 3,
    };
    let is_group_conversation = options
        .conversation
        .as_ref()
        .is_some_and(|conversation| conversation.group_conversation);
    let flags = build_flags(&[
        (matches!(options.sound, Some(Sound::Silent)), FLAG_SILENT),
        (options.bypass_dnd, FLAG_BYPASS_DND),
        (options.alerts_once(), FLAG_ALERTS_ONCE),
        (options.replace_only || is_update, FLAG_REPLACES_ONLY),
        (options.reports_dismissal, FLAG_REPORTS_DISMISSAL),
        (options.persistent, FLAG_PERSISTENT),
        (is_group_conversation, FLAG_GROUP_CONVERSATION),
        (options.hides_suggested_actions, FLAG_NO_SUGGESTED_ACTIONS),
    ]);
    // -1 without progress, 0 when indeterminate; a `current` past `total` just means done.
    let (progress_current, progress_total) = match options.progress {
        None => (0, -1),
        Some(Progress::Indeterminate) => (0, 0),
        // Java takes ints, so a `total` past `jint::MAX` is scaled down with its ratio kept.
        Some(Progress::Determinate { current, total }) => {
            let (current, total) = scale_progress(current, total, jint::MAX as u32);
            (current as jint, total as jint)
        }
    };
    let timeout = options.timeout.map_or(-1, |timeout| {
        timeout.as_millis().min(jlong::MAX as u128) as jlong
    });
    let visibility: jint = match options.lock_screen_visibility {
        None => -2,
        Some(LockScreenVisibility::Public) => 0,
        Some(LockScreenVisibility::Private) => 1,
        Some(LockScreenVisibility::Secret) => 2,
    };
    // With messages, MessagingStyle shows the conversation's name itself.
    let subtitle = options
        .subtitle
        .as_deref()
        .filter(|_| options.messages.is_empty());

    let id = env.new_string(&options.id)?;
    let title = build_optional_string(env, options.display_title())?;
    let body = build_optional_string(env, options.display_body())?;
    let subtitle = build_optional_string(env, subtitle)?;
    let channel = match &options.channel {
        Some(channel) => {
            let (group_id, group_name) = channel
                .group
                .as_ref()
                .map(|(id, name)| (id.as_str(), name.as_str()))
                .unzip();
            let channel = [
                Some(channel.id.as_str()),
                Some(channel.name.as_str()),
                channel.description.as_deref(),
                group_id,
                group_name,
            ];
            build_string_array(env, channel.into_iter())?
        }
        None => JObject::null(),
    };
    let group = build_optional_string(env, options.group.as_deref())?;
    // Java would block decoding a FIFO, so an image or avatar that can't be read is left out.
    // `show` fails on such an image first, so only progress updates and notices go without one.
    let image = get_readable_image(options.image.as_deref()).unwrap_or_else(|error| {
        log_warn!(
            "couldn't use the image of notification {}, so leaving it out: {error}",
            options.id
        );
        None
    });
    let image = build_optional_string(env, image)?;
    let mut checked_avatars = HashMap::new();
    let conversation = match &options.conversation {
        Some(conversation) => {
            let conversation = [
                Some(conversation.id.as_str()),
                Some(conversation.name.as_str()),
                get_readable_avatar(conversation.icon.as_deref(), &mut checked_avatars),
            ];
            build_string_array(env, conversation.into_iter())?
        }
        None => JObject::null(),
    };
    let messages = &options.messages;
    let sender_ids = build_string_array(
        env,
        messages
            .iter()
            .map(|message| Some(message.sender.id.as_str())),
    )?;
    let sender_names = build_string_array(
        env,
        messages
            .iter()
            .map(|message| Some(message.sender.name.as_str())),
    )?;
    let sender_icons = build_string_array(
        env,
        messages.iter().map(|message| {
            get_readable_avatar(message.sender.icon.as_deref(), &mut checked_avatars)
        }),
    )?;
    let texts = build_string_array(
        env,
        messages.iter().map(|message| Some(message.text.as_str())),
    )?;
    let timestamps = {
        let millis: Vec<jlong> = messages
            .iter()
            .map(|message| to_epoch_millis(message.timestamp))
            .collect();
        let array = env.new_long_array(millis.len() as jint)?;
        env.set_long_array_region(&array, 0, &millis)?;
        array
    };
    // Like avatars, a message's image that can't be used is left out and never fails the show.
    let message_images = build_string_array(
        env,
        messages.iter().map(|message| {
            get_readable_image(message.image.as_deref()).unwrap_or_else(|error| {
                log_warn!(
                    "couldn't use the image of a message of notification {}, so leaving it out: \
                     {error}",
                    options.id
                );
                None
            })
        }),
    )?;
    let metadata = &options.metadata;
    let metadata_keys =
        build_string_array(env, metadata.iter().map(|(key, _)| Some(key.as_str())))?;
    let metadata_values =
        build_string_array(env, metadata.iter().map(|(_, value)| Some(value.as_str())))?;
    let actions = &options.actions;
    let action_ids =
        build_string_array(env, actions.iter().map(|action| Some(action.id.as_str())))?;
    let action_titles = build_string_array(
        env,
        actions.iter().map(|action| Some(action.title.as_str())),
    )?;
    let action_placeholders = build_string_array(
        env,
        actions.iter().map(|action| action.placeholder.as_deref()),
    )?;
    let action_kinds = build_int_array(
        env,
        actions.iter().map(|action| match action.kind {
            ActionKind::Button => ACTION_KIND_BUTTON,
            ActionKind::Reply => ACTION_KIND_REPLY,
        }),
    )?;
    let action_flags = build_int_array(
        env,
        actions.iter().map(|action| {
            build_flags(&[
                (action.foreground, ACTION_FLAG_FOREGROUND),
                (
                    action.authentication_required,
                    ACTION_FLAG_AUTHENTICATION_REQUIRED,
                ),
            ])
        }),
    )?;
    // The semantic action codes of `Interactions.java`, 0 being none.
    let action_semantics = build_int_array(
        env,
        actions.iter().map(|action| match action.semantic_action {
            None => 0,
            Some(SemanticAction::MarkAsRead) => 1,
            Some(SemanticAction::Delete) => 2,
            Some(SemanticAction::Archive) => 3,
            Some(SemanticAction::Mute) => 4,
            Some(SemanticAction::Unmute) => 5,
        }),
    )?;

    let post = call(
        env,
        class,
        "prepare",
        PREPARE_SIGNATURE,
        &[
            JValue::Object(context),
            JValue::Object(&id),
            JValue::Object(&title),
            JValue::Object(&body),
            JValue::Object(&subtitle),
            JValue::Object(&channel),
            JValue::Int(urgency),
            JValue::Int(flags),
            JValue::Object(&group),
            JValue::Object(&image),
            JValue::Object(&conversation),
            JValue::Object(&sender_ids),
            JValue::Object(&sender_names),
            JValue::Object(&sender_icons),
            JValue::Object(&texts),
            JValue::Object(&timestamps),
            JValue::Object(&message_images),
            JValue::Int(progress_current),
            JValue::Int(progress_total),
            JValue::Long(options.progress_generation as jlong),
            JValue::Long(options.display_timestamp().map_or(-1, to_epoch_millis)),
            JValue::Long(timeout),
            JValue::Int(visibility),
            JValue::Object(&metadata_keys),
            JValue::Object(&metadata_values),
            JValue::Object(&action_ids),
            JValue::Object(&action_titles),
            JValue::Object(&action_placeholders),
            JValue::Object(&action_kinds),
            JValue::Object(&action_flags),
            JValue::Object(&action_semantics),
        ],
    )?;
    Ok(post.l()?)
}

/// `image` as Java takes it, or an error if it can't be read. `schedule::check_image` checks the
/// same, so the two must stay alike.
fn get_readable_image(image: Option<&Path>) -> Result<Option<&str>> {
    let Some(image) = image else {
        return Ok(None);
    };
    crate::check_readable_file(image)?;
    image.to_str().map(Some).ok_or(Error::InvalidNotification)
}

/// `avatar` as Java takes it, or `None` if it can't be read. `checked` keeps each path's answer,
/// since many messages can share a sender.
fn get_readable_avatar<'a>(
    avatar: Option<&'a Path>,
    checked: &mut HashMap<&'a Path, bool>,
) -> Option<&'a str> {
    let avatar = avatar?;
    let path = avatar.to_str()?;
    let is_readable = *checked
        .entry(avatar)
        .or_insert_with(|| crate::check_readable_file(avatar).is_ok());
    is_readable.then_some(path)
}

/// The (channel id, conversation id) pair a scope passes to Java.
fn get_scope_ids(scope: &SettingsScope) -> (Option<&str>, Option<&str>) {
    match scope {
        SettingsScope::App => (None, None),
        SettingsScope::Channel { channel_id } => (Some(channel_id), None),
        SettingsScope::Conversation {
            channel_id,
            conversation_id,
        } => (Some(channel_id), Some(conversation_id)),
    }
}

/// A settings value from Java as a bool, -1 being unknown.
fn map_setting(value: jint) -> Option<bool> {
    match value {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

impl From<jni::errors::Error> for Error {
    fn from(error: jni::errors::Error) -> Self {
        Error::Platform(format!("a Java call failed: {error}"))
    }
}

/// Milliseconds since the Unix epoch, as Java counts time; earlier times count as the epoch.
fn to_epoch_millis(time: SystemTime) -> jlong {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            since.as_millis().min(jlong::MAX as u128) as jlong
        })
}

/// A Java string, or null.
fn build_optional_string<'local>(
    env: &mut JNIEnv<'local>,
    text: Option<&str>,
) -> Result<JObject<'local>> {
    Ok(match text {
        Some(text) => env.new_string(text)?.into(),
        None => JObject::null(),
    })
}

/// A Java `String[]`, with nulls for the `None`s.
fn build_string_array<'local, 'a>(
    env: &mut JNIEnv<'local>,
    strings: impl ExactSizeIterator<Item = Option<&'a str>>,
) -> Result<JObject<'local>> {
    let array = env.new_object_array(strings.len() as jint, "java/lang/String", JObject::null())?;
    for (index, string) in strings.enumerate() {
        if let Some(string) = string {
            let string = env.new_string(string)?;
            env.set_object_array_element(&array, index as jint, string)?;
        }
    }
    Ok(array.into())
}

fn build_int_array<'local>(
    env: &mut JNIEnv<'local>,
    values: impl Iterator<Item = jint>,
) -> Result<JObject<'local>> {
    let values: Vec<jint> = values.collect();
    let array = env.new_int_array(values.len() as jint)?;
    env.set_int_array_region(&array, 0, &values)?;
    Ok(array.into())
}

/// The bits of the flags that are set.
fn build_flags(flags: &[(bool, jint)]) -> jint {
    flags
        .iter()
        .filter(|(is_set, _)| *is_set)
        .fold(0, |bits, (_, flag)| bits | flag)
}

/// A Java string as a Rust one, or `None` for null.
fn read_string(env: &mut JNIEnv<'_>, string: &JObject<'_>) -> Result<Option<String>> {
    if string.is_null() {
        return Ok(None);
    }
    // SAFETY: our Java code (and `toString`) only ever hands strings to these reads.
    let string = unsafe { env.get_string_unchecked(<&JString>::from(string)) }?;
    Ok(Some(string.into()))
}

/// A Java `String[]` our Java code built, with nulls as empty strings.
fn read_strings(env: &mut JNIEnv<'_>, array: &JObject<'_>) -> Result<Vec<String>> {
    if array.is_null() {
        return Ok(Vec::new());
    }
    let array = <&JObjectArray>::from(array);
    let length = env.get_array_length(array)?;
    let mut strings = Vec::with_capacity(usize::try_from(length).unwrap_or_default());
    for index in 0..length {
        let element = env.get_object_array_element(array, index)?;
        strings.push(read_string(env, &element)?.unwrap_or_default());
    }
    Ok(strings)
}
