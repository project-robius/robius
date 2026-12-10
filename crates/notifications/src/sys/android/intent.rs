//! Interactions arriving as intents: from the toolkit's receiver and router, and from the receiver
//! and activity watcher Java registers itself.

use jni::{
    objects::{GlobalRef, JClass, JObject, JValue},
    sys::jint,
    JNIEnv,
};
use robius_android_env::RawIntent;

use super::{
    call,
    completion::{CompletionInner, Hold},
    read_string, read_strings, with_java, ContextKind,
};
use crate::{
    callback,
    completion::Completion,
    interaction::{self, Interaction, InteractionKind},
    show, Result,
};

/// The action of every intent of ours; must match `InteractionIntents.java`.
pub(super) const ACTION_INTERACTION: &str = "robius.notifications.INTERACTION";

// These must match the `KIND_*` constants in `InteractionIntents.java`.
const KIND_ACTIVATED: jint = 0;
const KIND_DISMISSED: jint = 1;
const KIND_ACTION: jint = 2;
const KIND_REPLY: jint = 3;
const KIND_OPEN_CONVERSATION: jint = 4;
const KIND_CLOSED: jint = 5;

/// The toolkit's receiver or router got one of our intents, on the main thread. A receiver's
/// delivery comes with a keep-alive, which holds the process until the app is done with it.
pub(super) fn on_intent(raw: RawIntent) {
    let RawIntent {
        env,
        intent,
        keep_alive,
    } = raw;
    // SAFETY: both are valid for this call, as robius-android-env promises.
    let (Ok(mut env), intent) = (unsafe { (JNIEnv::from_raw(env), JObject::from_raw(intent)) })
    else {
        return;
    };
    let hold = keep_alive.map_or(Hold::None, Hold::KeepAlive);
    receive(&mut env, &intent, CompletionInner::new(hold));
}

/// Our runtime receiver or activity watcher got one of our intents, on the main thread. `hold` is
/// the receiver's broadcast in fallback mode, else null.
pub(super) fn receive_from_java(
    env: &mut JNIEnv<'_>,
    class: &JClass<'_>,
    intent: &JObject<'_>,
    hold: &JObject<'_>,
) {
    let inner = if hold.is_null() {
        CompletionInner::new(Hold::None)
    } else {
        match env.new_global_ref(hold) {
            Ok(hold) => CompletionInner::for_broadcast(env, class, hold),
            // Java's own deadline still finishes the broadcast.
            Err(error) => {
                log_error!("couldn't keep a notification broadcast: {error}");
                CompletionInner::new(Hold::None)
            }
        }
    };
    receive(env, intent, inner);
}

/// Counts the interaction as pending from now on, and reads it on the callback thread, since
/// reading may load the dex and the secret, which the main thread mustn't wait for.
fn receive(env: &mut JNIEnv<'_>, intent: &JObject<'_>, inner: CompletionInner) {
    let expiry = inner.expiry();
    let completion = Completion::new(inner);
    let intent = match env.new_global_ref(intent) {
        Ok(intent) => intent,
        Err(error) => {
            log_error!("couldn't keep a notification intent: {error}");
            return;
        }
    };
    callback::run(move || match read_interaction(&intent) {
        Ok(Some(interaction)) => {
            expiry.set_notification_id(&interaction.notification_id);
            interaction::deliver(interaction, completion);
        }
        // Forged, or nothing the app hears about, like a timeout.
        Ok(None) => {}
        Err(error) => log_error!("couldn't read a notification intent: {error}"),
    });
}

fn read_interaction(intent: &GlobalRef) -> Result<Option<Interaction>> {
    with_java(ContextKind::Application, |env, _, class| {
        let parsed = call(
            env,
            class,
            "parse",
            "(Landroid/content/Intent;)Ljava/lang/Object;",
            &[JValue::Object(intent.as_obj())],
        )?
        .l()?;
        if parsed.is_null() {
            return Ok(None);
        }
        let notification_id = read_string_field(env, &parsed, "id")?;
        let progress_generation = env.get_field(&parsed, "progressGeneration", "J")?.j()?;
        if progress_generation != 0 {
            show::remove_closed_progress(&notification_id, progress_generation as u64);
        }
        let detail = read_string_field(env, &parsed, "detail")?;
        let kind = match env.get_field(&parsed, "kind", "I")?.i()? {
            KIND_CLOSED => return Ok(None),
            KIND_ACTIVATED => InteractionKind::Activated,
            KIND_DISMISSED => InteractionKind::Dismissed,
            KIND_ACTION => InteractionKind::Action { id: detail },
            KIND_REPLY => InteractionKind::Reply {
                action_id: detail,
                text: read_string_field(env, &parsed, "reply")?,
            },
            KIND_OPEN_CONVERSATION => InteractionKind::OpenConversation {
                conversation_id: detail,
            },
            _ => return Ok(None),
        };
        let keys = env.get_field(&parsed, "keys", "[Ljava/lang/String;")?.l()?;
        let keys = read_strings(env, &keys)?;
        let values = env
            .get_field(&parsed, "values", "[Ljava/lang/String;")?
            .l()?;
        let values = read_strings(env, &values)?;
        Ok(Some(Interaction {
            notification_id,
            kind,
            metadata: keys.into_iter().zip(values).collect(),
            activation_token: None,
        }))
    })
}

fn read_string_field(env: &mut JNIEnv<'_>, object: &JObject<'_>, name: &str) -> Result<String> {
    let field = env.get_field(object, name, "Ljava/lang/String;")?.l()?;
    Ok(read_string(env, &field)?.unwrap_or_default())
}
