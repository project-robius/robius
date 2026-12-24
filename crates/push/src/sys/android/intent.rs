//! The intents that UnifiedPush distributors and Google Play services send: taken on the main
//! thread, and handled on the worker in the order they came.

use std::sync::Arc;

use jni::{
    objects::{GlobalRef, JObject},
    JNIEnv,
};
use robius_android_env::{KeepAliveHandle, RawIntent};

use super::{
    apply_endpoint,
    class::{self, Received},
    discover_providers, find_instance, get_package_name, load_state, queue_emit,
    queue_registration, save_or_log, split_registration_id, worker, Backend, Instance, BACKEND,
    TOKEN_PLACEHOLDER,
};
use crate::{
    emit,
    hold::{Expiry, Hold},
    lock,
    state::{SavedProviderKind, StateFile},
    webpush::generate_token,
    Error, ProviderKind, PushEvent, PushMessage,
};

const NEW_ENDPOINT: &str = "org.unifiedpush.android.connector.NEW_ENDPOINT";
const REGISTRATION_FAILED: &str = "org.unifiedpush.android.connector.REGISTRATION_FAILED";
const UNREGISTERED: &str = "org.unifiedpush.android.connector.UNREGISTERED";
const MESSAGE: &str = "org.unifiedpush.android.connector.MESSAGE";
const TEMP_UNAVAILABLE: &str = "org.unifiedpush.android.connector.TEMP_UNAVAILABLE";
const GMS_MESSAGE: &str = "com.google.android.c2dm.intent.RECEIVE";
const GMS_REGISTRATION: &str = "com.google.android.c2dm.intent.REGISTRATION";

/// Keeps the process running until it drops, for intents that came to a receiver.
type KeepAlive = Option<Box<dyn KeepAliveHandle>>;

/// An intent's keep-alive, shared by its handling and the hold of the event it brings, so the
/// process keeps running until both are done.
type SharedKeepAlive = Option<Arc<dyn KeepAliveHandle>>;

/// Has the toolkit hand us the intents of every action we handle.
pub(super) fn register_handlers() {
    for action in [
        NEW_ENDPOINT,
        REGISTRATION_FAILED,
        UNREGISTERED,
        MESSAGE,
        TEMP_UNAVAILABLE,
        GMS_MESSAGE,
        GMS_REGISTRATION,
    ] {
        if !robius_android_env::register_intent_handler(action, take) {
            log_warn!("something else already takes {action} intents, so push doesn't get them");
        }
    }
}

/// Keeps the intent for the worker, on the main thread, which must not wait on our work.
fn take(raw: RawIntent) {
    let RawIntent {
        env,
        intent,
        keep_alive,
    } = raw;
    let kept = crate::catch_panic(|| {
        // SAFETY: the toolkit's pointers are valid during this call.
        let env = unsafe { JNIEnv::from_raw(env) }.ok()?;
        let intent = unsafe { JObject::from_raw(intent) };
        env.new_global_ref(&intent).ok()
    });
    match kept.flatten() {
        Some(intent) => worker::submit(move || handle(&intent, keep_alive)),
        // The keep-alive drops, which lets the broadcast go.
        None => log_error!("couldn't keep a push intent"),
    }
}

fn handle(intent: &GlobalRef, keep_alive: KeepAlive) {
    let keep_alive: SharedKeepAlive = keep_alive.map(Arc::from);
    let received = match class::parse(intent) {
        Ok(received) => received,
        Err(error) => {
            log_error!("couldn't read a push intent: {error}");
            return;
        }
    };
    match received.action.as_str() {
        NEW_ENDPOINT => on_new_endpoint(received, &keep_alive),
        REGISTRATION_FAILED => on_registration_failed(received),
        UNREGISTERED => on_unregistered(received, &keep_alive),
        MESSAGE => on_message(received, &keep_alive),
        // It sends NEW_ENDPOINT once it's back, and until then pushes wait on its server.
        TEMP_UNAVAILABLE => log_info!("a push distributor's server is down for now"),
        GMS_MESSAGE => on_gms_message(received, intent, &keep_alive),
        GMS_REGISTRATION => on_gms_registration(received, &keep_alive),
        _ => {}
    }
}

fn on_new_endpoint(received: Received, keep_alive: &SharedKeepAlive) {
    let (Some(token), Some(url)) = (received.token, received.endpoint) else {
        return;
    };
    let distributor = {
        let mut backend = lock(&BACKEND);
        let Backend {
            state,
            awaiting_endpoint,
        } = &mut *backend;
        let Some(state) = load_or_log(state) else {
            return;
        };
        let Some(instance) = find_instance(state, &token, SavedProviderKind::UnifiedPush) else {
            return;
        };
        let distributor = state.instances[&instance].provider.id.clone();
        let hold = build_hold(keep_alive);
        apply_endpoint(state, awaiting_endpoint, &instance, url, hold);
        distributor
    };
    acknowledge(&distributor, &token, received.id.as_deref());
}

fn on_registration_failed(received: Received) {
    let Some(token) = received.token else {
        return;
    };
    let mut backend = lock(&BACKEND);
    let Backend {
        state,
        awaiting_endpoint,
    } = &mut *backend;
    let Some(state) = load_or_log(state) else {
        return;
    };
    let Some(instance) = find_instance(state, &token, SavedProviderKind::UnifiedPush) else {
        return;
    };
    let Some(entry) = state.instances.get_mut(&instance) else {
        return;
    };
    // UnifiedPush has us ignore a failure for a token that already got its endpoint...
    if entry.endpoint.is_some() {
        return;
    }
    // ...and use a new token for the next try.
    match generate_token() {
        Ok(new_token) => {
            entry.token = new_token;
            save_or_log(state);
        }
        Err(error) => log_error!("couldn't make a new push token: {error}"),
    }
    awaiting_endpoint.remove(&instance);
    queue_emit(PushEvent::RegistrationFailed {
        instance,
        error: map_reason(received.reason.as_deref()),
    });
}

fn on_unregistered(received: Received, keep_alive: &SharedKeepAlive) {
    let Some(token) = received.token else {
        return;
    };
    // AND_3.1 distributors may name another distributor to use instead. Looking for it takes
    // several calls to Android, and any app can send this intent, so only for a token of ours.
    let replacement = received
        .distributor
        .filter(|_| has_token(&token))
        .and_then(|package| {
            discover_providers().ok()?.into_iter().find(|provider| {
                provider.kind == ProviderKind::UnifiedPush && provider.id == package
            })
        });
    let mut backend = lock(&BACKEND);
    let Backend {
        state,
        awaiting_endpoint,
    } = &mut *backend;
    let Some(state) = load_or_log(state) else {
        return;
    };
    // Looked up again, since the token may have been replaced meanwhile.
    let Some(instance) = find_instance(state, &token, SavedProviderKind::UnifiedPush) else {
        return;
    };
    if let Some(provider) = replacement {
        let switched = state.instances.get_mut(&instance).and_then(|entry| {
            if entry.provider.id == provider.id {
                return None;
            }
            let new_token = generate_token()
                .map_err(|error| log_error!("couldn't make a new push token: {error}"))
                .ok()?;
            entry.provider = (&provider).into();
            entry.token = new_token;
            entry.endpoint = None;
            Some(entry.clone())
        });
        if let Some(entry) = switched {
            save_or_log(state);
            // The old endpoint stays until the new one replaces it in a NewEndpoint.
            queue_registration(&instance, &entry);
            return;
        }
    }
    state.instances.remove(&instance);
    save_or_log(state);
    awaiting_endpoint.remove(&instance);
    queue_emit(PushEvent::Unregistered {
        instance,
        hold: build_hold(keep_alive),
    });
}

fn on_message(received: Received, keep_alive: &SharedKeepAlive) {
    let Some(token) = received.token else {
        return;
    };
    let found = {
        let mut backend = lock(&BACKEND);
        let Some(state) = load_or_log(&mut backend.state) else {
            return;
        };
        find_instance(state, &token, SavedProviderKind::UnifiedPush).map(|instance| {
            let entry = &state.instances[&instance];
            let found = (entry.keys.clone(), entry.provider.id.clone());
            (instance, found)
        })
    };
    let Some((instance, (keys, distributor))) = found else {
        return;
    };
    if let Some(message) = received.message {
        let data = keys.decrypt_or_raw(message);
        emit(PushEvent::Message(PushMessage::new(
            Some(instance),
            data,
            build_hold(keep_alive),
        )));
    }
    acknowledge(&distributor, &token, received.id.as_deref());
}

fn on_gms_message(received: Received, intent: &GlobalRef, keep_alive: &SharedKeepAlive) {
    // Google Play services waits for this before it sends more.
    if let Err(error) = class::gms_acknowledge(intent) {
        log_warn!("couldn't acknowledge Google Play services' message: {error}");
    }
    match received.message_type.as_deref() {
        // Data messages have no type, or "gcm".
        None | Some("gcm") => {}
        Some("deleted_messages") => {
            on_gms_messages_dropped(received, keep_alive);
            return;
        }
        Some(message_type) => {
            log_info!("ignoring Google Play services' message of type {message_type}");
            return;
        }
    }
    let (Some(token), Some(message)) = (received.token, received.message) else {
        return;
    };
    let found = {
        let mut backend = lock(&BACKEND);
        let Some(state) = load_or_log(&mut backend.state) else {
            return;
        };
        find_instance(state, &token, SavedProviderKind::Fcm)
            .map(|instance| (state.instances[&instance].keys.clone(), instance))
    };
    let Some((keys, instance)) = found else {
        return;
    };
    let data = keys.decrypt_or_raw(message);
    emit(PushEvent::Message(PushMessage::new(
        Some(instance),
        data,
        build_hold(keep_alive),
    )));
    if let Err(error) = class::gms_mark_handled(intent) {
        log_warn!("couldn't tell Google Play services that the message was handled: {error}");
    }
}

/// FCM threw away the messages that were waiting for this device, e.g. since they were more than 100.
fn on_gms_messages_dropped(received: Received, keep_alive: &SharedKeepAlive) {
    let instances: Vec<String> = {
        let mut backend = lock(&BACKEND);
        let Some(state) = load_or_log(&mut backend.state) else {
            return;
        };
        match &received.token {
            Some(token) => find_instance(state, token, SavedProviderKind::Fcm)
                .into_iter()
                .collect(),
            // It doesn't say whose they were, so any instance may have lost some.
            None => state
                .instances
                .iter()
                .filter(|(_, entry)| entry.provider.kind == SavedProviderKind::Fcm)
                .map(|(instance, _)| instance.clone())
                .collect(),
        }
    };
    for instance in instances {
        emit(PushEvent::MessagesDropped {
            instance,
            hold: build_hold(keep_alive),
        });
    }
}

/// Google Play services' registration broadcast: a new FCM token for one of ours, or the end of it.
fn on_gms_registration(received: Received, keep_alive: &SharedKeepAlive) {
    let Some(registration_id) = received.registration_id else {
        if let Some(error) = received.error {
            log_warn!("Google Play services couldn't refresh a registration: {error}");
        }
        return;
    };
    let Some((token, fcm_token)) = split_registration_id(&registration_id) else {
        return;
    };
    let package_name = match get_package_name() {
        Ok(name) => name,
        Err(error) => {
            log_error!("couldn't read the app's package name: {error}");
            return;
        }
    };
    let mut backend = lock(&BACKEND);
    let Backend {
        state,
        awaiting_endpoint,
    } = &mut *backend;
    let Some(state) = load_or_log(state) else {
        return;
    };
    let Some(instance) = find_instance(state, token, SavedProviderKind::Fcm) else {
        return;
    };
    // The token is the package name once Google Play services drops the registration.
    if fcm_token == package_name {
        state.instances.remove(&instance);
        save_or_log(state);
        awaiting_endpoint.remove(&instance);
        queue_emit(PushEvent::Unregistered {
            instance,
            hold: build_hold(keep_alive),
        });
        return;
    }
    let Some(template) = state.instances[&instance]
        .fcm
        .as_ref()
        .map(|fcm| fcm.endpoint_template.clone())
    else {
        return;
    };
    let url = template.replace(TOKEN_PLACEHOLDER, fcm_token);
    let hold = build_hold(keep_alive);
    apply_endpoint(state, awaiting_endpoint, &instance, url, hold);
}

/// Sends UnifiedPush's MESSAGE_ACK if the intent had a message id, as every one with an id needs.
fn acknowledge(distributor: &str, token: &str, id: Option<&str>) {
    if let Some(id) = id {
        if let Err(error) = class::send_acknowledge(distributor, token, id) {
            log_warn!("couldn't acknowledge a push distributor's intent: {error}");
        }
    }
}

/// Whether `token` is one of our UnifiedPush registrations'.
fn has_token(token: &str) -> bool {
    let mut backend = lock(&BACKEND);
    load_or_log(&mut backend.state)
        .is_some_and(|state| find_instance(state, token, SavedProviderKind::UnifiedPush).is_some())
}

/// The state, or `None` after logging why it couldn't be loaded. The intent is dropped then,
/// which for a message means the distributor sends it again later, as it got no ack.
fn load_or_log(state: &mut Option<StateFile<Instance>>) -> Option<&mut StateFile<Instance>> {
    load_state(state)
        .map_err(|error| log_error!("couldn't load the push state: {error}"))
        .ok()
}

/// The error for UnifiedPush's REGISTRATION_FAILED reason.
fn map_reason(reason: Option<&str>) -> Error {
    match reason {
        Some("NETWORK") => Error::Network,
        Some("ACTION_REQUIRED") => Error::ActionRequired,
        Some("VAPID_REQUIRED") => Error::VapidRequired,
        // "INTERNAL_ERROR", none, or one from a newer version of UnifiedPush.
        Some(reason) => {
            Error::Platform(format!("the push distributor couldn't register ({reason})"))
        }
        None => Error::Platform("the push distributor couldn't register".to_owned()),
    }
}

/// The hold that keeps the intent's keep-alive while the app has the event it brought.
fn build_hold(keep_alive: &SharedKeepAlive) -> Hold {
    let Some(keep_alive) = keep_alive.clone() else {
        return Hold::none();
    };
    let expiry = Expiry::new();
    let on_expiring = expiry.clone();
    keep_alive.on_expiring(Box::new(move || on_expiring.expire()));
    Hold::new(expiry, move || drop(keep_alive))
}
