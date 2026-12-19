//! The Android backend: UnifiedPush (AND_3.1.0) to any installed distributor, and Google Play
//! services' FCM Web Push through its Messenger IPC, the way UnifiedPush's embedded FCM
//! distributor does it. See `unsupported.rs` for what each item does.
//!
//! Every instance has a random token: UnifiedPush's connection token, or the one in the subtype
//! Google Play services registers it under. Their intents name it, and only the provider knows
//! it, so intents with tokens we don't have are ignored.
//!
//! All state lives in `BACKEND`. Whatever changes it queues the events it causes on the worker
//! while it holds the lock, so the app gets them in the order of the changes.

mod class;
mod intent;
mod worker;

use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{Mutex, OnceLock},
};

use serde::{Deserialize, Serialize};

use self::class::GmsReply;
use crate::{
    emit,
    hold::Hold,
    lock,
    state::{build_registration, SavedEndpoint, SavedProvider, SavedProviderKind, StateFile},
    webpush::{decode_base64url, encode_base64url, generate_token, WebPushKeys},
    Error, FcmGateway, Provider, ProviderKind, PushEvent, RegisterOptions, Registration, Result,
};

pub(crate) const SUPPORTED: bool = true;

const GMS_PROVIDER_ID: &str = "fcm";
const GMS_PROVIDER_NAME: &str = "Google Play services";
/// FCM's own Web Push endpoint, for app servers that sign with the VAPID key the token has.
const FCM_ENDPOINT_TEMPLATE: &str = "https://fcm.googleapis.com/fcm/send/{token}";
/// Where `FcmGateway::endpoint_template` takes the FCM token.
const TOKEN_PLACEHOLDER: &str = "{token}";
/// The length of an uncompressed P-256 public key, which a VAPID key is.
const VAPID_KEY_LEN: usize = 65;

/// What we keep for an instance.
#[derive(Clone, Serialize, Deserialize)]
struct Instance {
    provider: SavedProvider,
    token: String,
    keys: WebPushKeys,
    /// The endpoint URL, once the provider gave one for this token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    endpoint: Option<String>,
    /// What the app registered with, for registering again with another distributor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vapid_public_key: Option<String>,
    /// How the token is registered with Google Play services, for its instances.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fcm: Option<FcmParams>,
}

impl Instance {
    fn new(provider: &Provider, token: String, keys: WebPushKeys) -> Self {
        Self {
            provider: provider.into(),
            token,
            keys,
            endpoint: None,
            description: None,
            vapid_public_key: None,
            fcm: None,
        }
    }
}

/// The VAPID key a Google Play services token is registered with, and the endpoint it makes.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FcmParams {
    vapid_public_key: String,
    endpoint_template: String,
}

struct Backend {
    /// Loaded by the first call that needs it.
    state: Option<StateFile<Instance>>,
    /// The instances `register` promised a `NewEndpoint` in this process, which they get even if
    /// the provider only repeats the saved endpoint.
    awaiting_endpoint: BTreeSet<String>,
}

static BACKEND: Mutex<Backend> = Mutex::new(Backend {
    state: None,
    awaiting_endpoint: BTreeSet::new(),
});

pub(crate) fn init(_app_id: &str) -> Result<()> {
    // Intents only reach Rust through a toolkit that ships components to hand them over.
    if robius_android_env::get_toolkit_components().is_none() {
        return Err(Error::Unsupported);
    }
    intent::register_handlers();
    // Off the app's startup path: the state loads, and instances whose provider is gone go.
    worker::submit(|| {
        if let Err(error) = check_providers() {
            log_warn!("couldn't look for push providers: {error}");
        }
    });
    Ok(())
}

pub(crate) fn get_providers() -> Result<Vec<Provider>> {
    check_providers()
}

pub(crate) fn register(instance: &str, options: RegisterOptions) -> Result<()> {
    let providers = check_providers()?;
    let RegisterOptions {
        provider: wanted,
        description,
        vapid_public_key,
        fcm_gateway,
        ..
    } = options;
    let vapid_public_key = vapid_public_key
        .as_deref()
        .map(normalize_vapid_key)
        .transpose()?;

    let mut backend = lock(&BACKEND);
    let Backend {
        state,
        awaiting_endpoint,
    } = &mut *backend;
    let state = load_state(state)?;
    let old = state.instances.get(instance).cloned();
    let provider = choose_provider(&providers, wanted.as_deref(), old.as_ref())?;
    let fcm = match provider.kind {
        ProviderKind::Fcm => Some(build_fcm_params(fcm_gateway, vapid_public_key.as_deref())?),
        _ => None,
    };
    let mut replaced = None;
    let mut entry = match old.clone() {
        Some(old) if old.provider.id == provider.id && old.fcm == fcm => old,
        // A new token for the new provider (or Google Play services key), with the same keys.
        Some(old) => {
            let keys = old.keys.clone();
            replaced = Some(old);
            Instance::new(provider, generate_token()?, keys)
        }
        None => Instance::new(provider, generate_token()?, WebPushKeys::generate()?),
    };
    // A distributor's name can change with an update.
    entry.provider = provider.into();
    entry.description = description;
    entry.vapid_public_key = vapid_public_key;
    entry.fcm = fcm;
    state.instances.insert(instance.to_owned(), entry.clone());
    if let Err(error) = state.save() {
        match old {
            Some(old) => state.instances.insert(instance.to_owned(), old),
            None => state.instances.remove(instance),
        };
        return Err(error);
    }

    if let Some(replaced) = replaced {
        queue_unregister(replaced);
    }
    match &entry.endpoint {
        Some(url) => {
            awaiting_endpoint.remove(instance);
            queue_emit(PushEvent::NewEndpoint {
                instance: instance.to_owned(),
                endpoint: entry.keys.build_endpoint(url.clone()),
                hold: Hold::none(),
            });
        }
        None => {
            awaiting_endpoint.insert(instance.to_owned());
        }
    }
    queue_registration(instance, &entry);
    Ok(())
}

pub(crate) fn unregister(instance: &str) -> Result<()> {
    let mut backend = lock(&BACKEND);
    let Backend {
        state,
        awaiting_endpoint,
    } = &mut *backend;
    let state = load_state(state)?;
    let Some(entry) = state.instances.remove(instance) else {
        return Ok(());
    };
    if let Err(error) = state.save() {
        state.instances.insert(instance.to_owned(), entry);
        return Err(error);
    }
    awaiting_endpoint.remove(instance);
    queue_unregister(entry);
    Ok(())
}

pub(crate) fn get_registration(instance: &str) -> Option<Registration> {
    let mut backend = lock(&BACKEND);
    let state = match load_state(&mut backend.state) {
        Ok(state) => state,
        Err(error) => {
            log_error!("couldn't load the push state: {error}");
            return None;
        }
    };
    let entry = state.instances.get(instance)?;
    let endpoint = entry.endpoint.as_ref().map(|url| SavedEndpoint::WebPush {
        url: url.clone(),
        public_key: entry.keys.public_key().to_owned(),
        auth: entry.keys.auth().to_owned(),
    });
    Some(build_registration(&entry.provider, endpoint.as_ref()))
}

/// The providers usable now, after forgetting the instances whose provider is gone.
fn check_providers() -> Result<Vec<Provider>> {
    let providers = discover_providers()?;
    forget_gone(&providers);
    Ok(providers)
}

/// The providers usable now, the default first: the distributor the user picked (or the only
/// one), else Google Play services, else the first distributor by name.
fn discover_providers() -> Result<Vec<Provider>> {
    let discovery = class::discover()?;
    if !discovery.has_unified_push_receiver && !discovery.has_gms_receiver {
        // The app's manifest lacks the receivers that cargo-makepad adds for this crate.
        return Err(Error::Unsupported);
    }
    let mut distributors: Vec<Provider> = discovery
        .distributors
        .into_iter()
        .map(|(id, name)| Provider {
            id,
            name,
            kind: ProviderKind::UnifiedPush,
        })
        .collect();
    let gms = discovery.is_gms_available.then(|| Provider {
        id: GMS_PROVIDER_ID.to_owned(),
        name: GMS_PROVIDER_NAME.to_owned(),
        kind: ProviderKind::Fcm,
    });
    let default = discovery
        .default_distributor
        .and_then(|package| {
            distributors
                .iter()
                .position(|provider| provider.id == package)
        })
        .or_else(|| (distributors.len() == 1).then_some(0));
    let mut providers = Vec::with_capacity(distributors.len() + 1);
    if let Some(index) = default {
        providers.push(distributors.remove(index));
        providers.append(&mut distributors);
        providers.extend(gms);
    } else {
        providers.extend(gms);
        providers.append(&mut distributors);
    }
    Ok(providers)
}

/// Forgets the instances whose provider is gone, and tells the app.
fn forget_gone(providers: &[Provider]) {
    let mut backend = lock(&BACKEND);
    let Backend {
        state,
        awaiting_endpoint,
    } = &mut *backend;
    let state = match load_state(state) {
        Ok(state) => state,
        Err(error) => {
            log_error!("couldn't load the push state: {error}");
            return;
        }
    };
    let gone: Vec<String> = state
        .instances
        .iter()
        .filter(|(_, entry)| {
            !providers
                .iter()
                .any(|provider| provider.id == entry.provider.id)
        })
        .map(|(instance, _)| instance.clone())
        .collect();
    if gone.is_empty() {
        return;
    }
    for instance in &gone {
        state.instances.remove(instance);
        awaiting_endpoint.remove(instance);
    }
    save_or_log(state);
    for instance in gone {
        queue_emit(PushEvent::Unregistered {
            instance,
            hold: Hold::none(),
        });
    }
}

/// `wanted`, else the saved instance's provider while it's there, else the default.
fn choose_provider<'a>(
    providers: &'a [Provider],
    wanted: Option<&str>,
    saved: Option<&Instance>,
) -> Result<&'a Provider> {
    let find = |id: &str| providers.iter().find(|provider| provider.id == id);
    match wanted {
        Some(id) => find(id).ok_or(Error::UnknownProvider),
        None => saved
            .and_then(|saved| find(&saved.provider.id))
            .or_else(|| providers.first())
            .ok_or(Error::NoProvider),
    }
}

/// How to register with Google Play services: with `gateway`, else straight with FCM for an app
/// server that signs with `vapid_public_key`, as UnifiedPush's embedded FCM distributor does,
/// else with UnifiedPush's gateway.
fn build_fcm_params(
    gateway: Option<FcmGateway>,
    vapid_public_key: Option<&str>,
) -> Result<FcmParams> {
    let gateway = match (gateway, vapid_public_key) {
        (Some(gateway), _) => gateway,
        (None, Some(key)) => FcmGateway {
            vapid_public_key: key.to_owned(),
            endpoint_template: FCM_ENDPOINT_TEMPLATE.to_owned(),
        },
        (None, None) => FcmGateway::unifiedpush(),
    };
    if !gateway.endpoint_template.contains(TOKEN_PLACEHOLDER) {
        return Err(Error::Platform(format!(
            "the FCM gateway's endpoint template has no {TOKEN_PLACEHOLDER}"
        )));
    }
    Ok(FcmParams {
        vapid_public_key: normalize_vapid_key(&gateway.vapid_public_key)?,
        endpoint_template: gateway.endpoint_template,
    })
}

/// `key` as distributors and Google Play services take it: base64url without padding.
fn normalize_vapid_key(key: &str) -> Result<String> {
    match decode_base64url(key.trim()) {
        Some(bytes) if bytes.len() == VAPID_KEY_LEN && bytes[0] == 4 => {
            Ok(encode_base64url(&bytes))
        }
        _ => Err(Error::Platform(
            "the VAPID public key isn't an uncompressed P-256 key in base64url".to_owned(),
        )),
    }
}

/// Queues sending `entry`'s registration to its provider, which answers with an intent or, for
/// Google Play services, a reply.
fn queue_registration(instance: &str, entry: &Instance) {
    let instance = instance.to_owned();
    let token = entry.token.clone();
    let kind = entry.provider.kind;
    let distributor = entry.provider.id.clone();
    let description = entry.description.clone();
    let vapid_public_key = entry.vapid_public_key.clone();
    let fcm = entry.fcm.clone();
    worker::submit(move || {
        let sent = match (kind, fcm) {
            (SavedProviderKind::Fcm, Some(fcm)) => {
                let vapid_public_key = fcm.vapid_public_key.clone();
                let (reply_instance, reply_token) = (instance.clone(), token.clone());
                class::gms_register(
                    &token,
                    &vapid_public_key,
                    Box::new(move |reply| {
                        worker::submit(move || {
                            on_gms_reply(&reply_instance, &reply_token, &fcm, reply);
                        });
                    }),
                )
            }
            (SavedProviderKind::Fcm, None) => Err(Error::Platform(
                "the saved Google Play services registration has no VAPID key".to_owned(),
            )),
            _ => class::send_register(
                &distributor,
                &token,
                description.as_deref(),
                vapid_public_key.as_deref(),
            ),
        };
        if let Err(error) = sent {
            fail_registration(&instance, &token, error);
        }
    });
}

/// Queues telling `entry`'s provider that it's no longer wanted.
fn queue_unregister(entry: Instance) {
    worker::submit(move || {
        let sent = match (entry.provider.kind, &entry.fcm) {
            (SavedProviderKind::Fcm, Some(fcm)) => {
                class::gms_unregister(&entry.token, &fcm.vapid_public_key)
            }
            (SavedProviderKind::Fcm, None) => Ok(()),
            _ => class::send_unregister(&entry.provider.id, &entry.token),
        };
        if let Err(error) = sent {
            log_warn!("couldn't unregister from a push provider: {error}");
        }
    });
}

/// Google Play services answered the registration of `instance` with `token`.
fn on_gms_reply(instance: &str, token: &str, fcm: &FcmParams, reply: GmsReply) {
    let fcm_token = match reply {
        Ok(registration_id) => match split_registration_id(&registration_id) {
            Some((kid_token, fcm_token)) if kid_token == token => fcm_token.to_owned(),
            _ => {
                let error = Error::Platform(
                    "Google Play services answered with an unexpected registration".to_owned(),
                );
                return fail_registration(instance, token, error);
            }
        },
        Err(error) => return fail_registration(instance, token, map_gms_error(&error)),
    };
    let mut backend = lock(&BACKEND);
    let Backend {
        state,
        awaiting_endpoint,
    } = &mut *backend;
    let state = match load_state(state) {
        Ok(state) => state,
        Err(error) => {
            log_error!("couldn't load the push state: {error}");
            return;
        }
    };
    // A token changes with its provider and Google Play services key, so this one is current.
    if !state
        .instances
        .get(instance)
        .is_some_and(|entry| entry.token == token)
    {
        return;
    }
    let url = fcm.endpoint_template.replace(TOKEN_PLACEHOLDER, &fcm_token);
    apply_endpoint(state, awaiting_endpoint, instance, url, Hold::none());
}

/// Tells the app that registering `instance` with `token` failed, unless that token already got
/// its endpoint (a refresh failed, and the endpoint still works) or was replaced.
fn fail_registration(instance: &str, token: &str, error: Error) {
    let mut backend = lock(&BACKEND);
    let Backend {
        state,
        awaiting_endpoint,
    } = &mut *backend;
    let state = match load_state(state) {
        Ok(state) => state,
        Err(load_error) => {
            log_error!("couldn't load the push state: {load_error}");
            return;
        }
    };
    match state.instances.get(instance) {
        Some(entry) if entry.token == token && entry.endpoint.is_none() => {
            awaiting_endpoint.remove(instance);
            queue_emit(PushEvent::RegistrationFailed {
                instance: instance.to_owned(),
                error,
            });
        }
        Some(entry) if entry.token == token => {
            log_warn!("refreshing a push registration failed, so it keeps its endpoint: {error}");
        }
        _ => {}
    }
}

/// The error for what Google Play services (or `Gms.java`) answered a registration with.
fn map_gms_error(error: &str) -> Error {
    match error {
        "SERVICE_NOT_AVAILABLE" => Error::Network,
        "UNSUPPORTED" | "UNAVAILABLE" => Error::ProviderUnavailable,
        "TIMEOUT" => Error::Platform("Google Play services didn't answer".to_owned()),
        error => Error::Platform(format!("Google Play services couldn't register ({error})")),
    }
}

/// Splits Google Play services' "<kid>:<FCM token>", where our kid is "<n>:<token>", into the
/// token and the FCM token. FCM tokens have colons of their own.
fn split_registration_id(registration_id: &str) -> Option<(&str, &str)> {
    let mut parts = registration_id.splitn(3, ':');
    let _kind = parts.next()?;
    let token = parts.next()?;
    let fcm_token = parts.next().filter(|fcm_token| !fcm_token.is_empty())?;
    Some((token, fcm_token))
}

/// Saves `url` as the endpoint of `instance`, and tells the app if it's new or `register` is
/// waiting for it, with `hold` for the time the OS gave the intent that brought it.
fn apply_endpoint(
    state: &mut StateFile<Instance>,
    awaiting_endpoint: &mut BTreeSet<String>,
    instance: &str,
    url: String,
    hold: Hold,
) {
    let Some(entry) = state.instances.get_mut(instance) else {
        return;
    };
    let is_new = entry.endpoint.as_deref() != Some(url.as_str());
    let endpoint = entry.keys.build_endpoint(url.clone());
    if is_new {
        entry.endpoint = Some(url);
        // Even unsaved, it's the endpoint that works now.
        save_or_log(state);
    }
    if awaiting_endpoint.remove(instance) || is_new {
        queue_emit(PushEvent::NewEndpoint {
            instance: instance.to_owned(),
            endpoint,
            hold,
        });
    }
}

/// The instance registered under `token` with a provider of `kind`.
fn find_instance(
    state: &StateFile<Instance>,
    token: &str,
    kind: SavedProviderKind,
) -> Option<String> {
    state
        .instances
        .iter()
        .find(|(_, entry)| entry.token == token && entry.provider.kind == kind)
        .map(|(instance, _)| instance.clone())
}

/// Hands `event` to the app on the worker, after what's already queued there.
fn queue_emit(event: PushEvent) {
    worker::submit(move || emit(event));
}

/// The state in `slot`, loaded from its file the first time.
fn load_state(slot: &mut Option<StateFile<Instance>>) -> Result<&mut StateFile<Instance>> {
    let state = match slot.take() {
        Some(state) => state,
        None => StateFile::load(get_state_path()?)?,
    };
    Ok(slot.insert(state))
}

fn save_or_log(state: &StateFile<Instance>) {
    if let Err(error) = state.save() {
        log_error!("couldn't save the push state: {error}");
    }
}

/// `robius-push/state.json` in the app's no-backup folder: keys don't belong in a backup.
fn get_state_path() -> Result<PathBuf> {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    if let Some(path) = PATH.get() {
        return Ok(path.clone());
    }
    let path = PathBuf::from(class::get_state_dir()?)
        .join("robius-push")
        .join("state.json");
    Ok(PATH.get_or_init(|| path).clone())
}

fn get_package_name() -> Result<&'static str> {
    static NAME: OnceLock<String> = OnceLock::new();
    if let Some(name) = NAME.get() {
        return Ok(name);
    }
    let name = class::get_package_name()?;
    Ok(NAME.get_or_init(|| name))
}

impl From<jni::errors::Error> for Error {
    fn from(error: jni::errors::Error) -> Self {
        Error::Platform(format!("a Java call failed: {error}"))
    }
}
