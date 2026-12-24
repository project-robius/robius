#![doc = include_str!("../README.md")]
// Without a backend, the code that feeds one goes unused.
#![cfg_attr(
    not(any(
        target_os = "android",
        target_os = "ios",
        target_os = "macos",
        target_os = "windows",
        all(target_os = "linux", not(target_env = "ohos")),
    )),
    allow(dead_code)
)]

// Logs failures that no caller hears about, with the `log` feature.
macro_rules! log_at {
    ($level:ident, $($arg:tt)+) => {{
        #[cfg(feature = "log")]
        log::$level!($($arg)+);
        #[cfg(not(feature = "log"))]
        let _ = format_args!($($arg)+);
    }};
}

#[allow(unused_macros)]
macro_rules! log_error {
    ($($arg:tt)+) => { log_at!(error, $($arg)+) };
}

#[allow(unused_macros)]
macro_rules! log_warn {
    ($($arg:tt)+) => { log_at!(warn, $($arg)+) };
}

#[allow(unused_macros)]
macro_rules! log_info {
    ($($arg:tt)+) => { log_at!(info, $($arg)+) };
}

mod error;
mod hold;
mod state;
mod sys;
#[cfg(any(
    target_os = "android",
    all(target_os = "linux", not(target_env = "ohos"))
))]
mod webpush;

use std::{
    fmt,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
};

pub use error::{Error, Result};
pub use hold::Hold;

/// A push service the app can register with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Provider {
    /// Stable id: a UnifiedPush distributor's package (Android) or D-Bus name (Linux),
    /// "fcm" for Google Play services, "apns", "wns".
    pub id: String,
    /// User-facing name, e.g. "ntfy", "Google Play services", "Apple Push Notification service".
    pub name: String,
    /// What kind of service it is.
    pub kind: ProviderKind,
}

/// A kind of push service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProviderKind {
    /// A UnifiedPush distributor, e.g. ntfy (Android, Linux).
    UnifiedPush,
    /// Firebase Cloud Messaging through Google Play services, as Web Push (Android).
    Fcm,
    /// The Apple Push Notification service (iOS, macOS).
    Apns,
    /// The Windows Push Notification Services (Windows).
    Wns,
}

/// Where the app server sends pushes for an instance.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Endpoint {
    /// A Web Push endpoint (UnifiedPush, or FCM Web Push). Payloads POSTed to `url` arrive as
    /// messages. `public_key` (P-256, uncompressed, base64url without padding) and `auth`
    /// (16 bytes, base64url) are for RFC 8291 encryption; senders that can't encrypt (Matrix
    /// homeservers) send plaintext, which also arrives.
    WebPush {
        url: String,
        public_key: String,
        auth: String,
    },
    /// An APNs device token, lowercase hex. `topic` is the app's bundle id.
    Apns {
        token: String,
        environment: ApnsEnvironment,
        topic: String,
    },
    /// A WNS channel URI.
    Wns { channel_uri: String },
}

/// Which APNs servers a token is for: the app server must send its pushes there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApnsEnvironment {
    /// The sandbox, for development builds (`aps-environment` "development").
    Development,
    /// Production, for App Store, TestFlight and other distribution builds.
    Production,
}

/// Something the push service did.
#[derive(Debug)]
#[non_exhaustive]
pub enum PushEvent {
    /// `instance` has a new endpoint; send it to the app server, replacing the old one. `hold`
    /// keeps the process running meanwhile, if the OS started or woke it for this event. That
    /// time can be short, and `register` gives the endpoint again on the app's next start.
    #[non_exhaustive]
    NewEndpoint {
        instance: String,
        endpoint: Endpoint,
        hold: Hold,
    },
    /// Registering `instance` failed.
    #[non_exhaustive]
    RegistrationFailed { instance: String, error: Error },
    /// The provider dropped `instance` (e.g. the distributor was uninstalled); stop using its
    /// endpoint. `hold` keeps the process running meanwhile, as for `NewEndpoint`.
    #[non_exhaustive]
    Unregistered { instance: String, hold: Hold },
    /// A push arrived.
    Message(PushMessage),
    /// The provider threw away messages that were waiting for `instance` while the device was
    /// offline, so ask the app server what they were about. Only Google Play services tells, e.g.
    /// after more than 100 messages. `hold` keeps the process running meanwhile, as for `NewEndpoint`.
    #[non_exhaustive]
    MessagesDropped { instance: String, hold: Hold },
}

/// A push message. Keeps the process running until it's dropped.
///
/// The OS gives the app limited time for a push it started or woke it for (Android ~25 s for a
/// UnifiedPush message, iOS ~30 s for a silent push), so drop the message once its work is done,
/// and stop early if [`on_expiring`](Self::on_expiring) says the time is up.
pub struct PushMessage {
    instance: Option<String>,
    data: Vec<u8>,
    hold: Hold,
}

impl PushMessage {
    pub(crate) fn new(instance: Option<String>, data: Vec<u8>, hold: Hold) -> Self {
        Self {
            instance,
            data,
            hold,
        }
    }

    /// The instance it was sent to, if the provider tells (APNs doesn't).
    pub fn instance(&self) -> Option<&str> {
        self.instance.as_deref()
    }

    /// The payload: decrypted when it was RFC 8291 encrypted for the instance's keys, else as sent.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Runs `f` once if the OS is about to take the process's time back before the message is dropped
    /// (on some thread; right away if that already happened).
    pub fn on_expiring(&self, f: impl FnOnce() + Send + 'static) {
        self.hold.on_expiring(f);
    }

    /// Drops the message, but keeps the process running until the returned hold drops too.
    pub fn into_hold(self) -> Hold {
        self.hold
    }
}

// The payload can hold anything the sender put in, so only its size is shown.
impl fmt::Debug for PushMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PushMessage")
            .field("instance", &self.instance)
            .field("data_len", &self.data.len())
            .field("hold", &self.hold)
            .finish()
    }
}

/// Options for `register`.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct RegisterOptions {
    /// Which provider to use, by `Provider::id`. With `None`, an instance keeps its saved
    /// provider, and a new one gets the default: the first of `get_providers()`, which says how
    /// it's picked. Android forgets an instance whose provider was uninstalled, with
    /// `PushEvent::Unregistered`, so it's new then.
    pub provider: Option<String>,
    /// Shown by some distributors, e.g. the account name. At most 100 bytes are sent.
    pub description: Option<String>,
    /// A VAPID public key (base64url) for app servers that sign with VAPID; `None` for Matrix.
    /// Google Play services registers with it too unless `fcm_gateway` is set, and the endpoint
    /// is then FCM's own.
    pub vapid_public_key: Option<String>,
    /// The FCM Web Push gateway to use with Google Play services. With `None`, Google Play
    /// services registers straight with FCM if `vapid_public_key` is set, else through
    /// UnifiedPush's public gateway.
    pub fcm_gateway: Option<FcmGateway>,
}

impl RegisterOptions {
    /// The saved or default provider, with no description, no VAPID key and no FCM gateway.
    pub fn new() -> Self {
        Self::default()
    }

    /// Uses the provider whose `Provider::id` is `id`, moving the instance there if it's
    /// registered with another.
    pub fn provider(mut self, id: impl Into<String>) -> Self {
        self.provider = Some(id.into());
        self
    }

    /// Sets the description some distributors show, e.g. the account name.
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Sets the VAPID public key (base64url) of an app server that signs with VAPID.
    pub fn vapid_public_key(mut self, key: impl Into<String>) -> Self {
        self.vapid_public_key = Some(key.into());
        self
    }

    /// Sets the FCM Web Push gateway to use with Google Play services.
    pub fn fcm_gateway(mut self, gateway: FcmGateway) -> Self {
        self.fcm_gateway = Some(gateway);
        self
    }
}

/// A Web Push proxy for FCM (UnifiedPush common-proxies' `wpfcm`).
///
/// FCM only takes Web Push requests signed with the VAPID key the token was registered with,
/// so app servers that don't sign (Matrix homeservers) send through a proxy that signs for them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FcmGateway {
    /// The proxy's VAPID public key, which GMS registers the token with.
    pub vapid_public_key: String,
    /// The endpoint URL with `{token}` where the FCM token goes.
    pub endpoint_template: String,
}

impl FcmGateway {
    /// UnifiedPush's public `wpfcm` proxy, used when `RegisterOptions` has neither an FCM gateway
    /// nor a VAPID key.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn unifiedpush() -> Self {
        Self {
            vapid_public_key: "BHNcG_luRWfsMIh1z2YxTNWlWHSMMciR8C3R1fwCdahG2zrnc3DRUltqtohzsiSRyUWsP7euJMxZ6Agb8lxBcHk".to_owned(),
            endpoint_template: "https://fcm.distributor.unifiedpush.org/wpfcm?t={token}".to_owned(),
        }
    }
}

/// What `register` saved for an instance.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Registration {
    /// The provider it's registered with.
    pub provider: Provider,
    /// Its endpoint, once the provider has given one.
    pub endpoint: Option<Endpoint>,
}

/// The most bytes of `RegisterOptions::description` that are sent.
const MAX_DESCRIPTION_LEN: usize = 100;

type Handler = dyn Fn(PushEvent) + Send + Sync;

static HANDLER: Mutex<Option<Arc<Handler>>> = Mutex::new(None);
static IS_INITIALIZED: AtomicBool = AtomicBool::new(false);
/// Held while `init` runs, so two can't run at once.
static INITIALIZING: Mutex<()> = Mutex::new(());

/// Sets the handler and starts listening. Call it once per process, as early as possible
/// (Makepad: `AppMain::init_process`), because the OS may start the process just to deliver
/// a push. `app_id` is the app's reverse-DNS id (the D-Bus name on Linux).
/// The handler runs on an arbitrary thread and must return quickly.
///
/// After it fails, it can be called again. It fails with `Error::AlreadyInitialized` once it
/// succeeded, and with `Error::Unsupported` on platforms without push.
pub fn init(app_id: &str, handler: impl Fn(PushEvent) + Send + Sync + 'static) -> Result<()> {
    if !sys::SUPPORTED {
        return Err(Error::Unsupported);
    }
    let _initializing = lock(&INITIALIZING);
    if IS_INITIALIZED.load(Ordering::SeqCst) {
        return Err(Error::AlreadyInitialized);
    }
    // The backend may deliver events as soon as it starts listening.
    *lock(&HANDLER) = Some(Arc::new(handler));
    match sys::init(app_id) {
        Ok(()) => {
            IS_INITIALIZED.store(true, Ordering::SeqCst);
            Ok(())
        }
        Err(error) => {
            *lock(&HANDLER) = None;
            Err(error)
        }
    }
}

/// The providers usable now, the default first: the UnifiedPush distributor the user picked
/// (Android: through UnifiedPush's link; Linux: in `UNIFIEDPUSH_DISTRIBUTOR`) or the only one,
/// else Google Play services (Android), else the first distributor by name (Linux: running ones
/// before those the bus can start).
pub fn get_providers() -> Result<Vec<Provider>> {
    ensure_initialized()?;
    sys::get_providers()
}

/// Registers (or refreshes) `instance`; the endpoint arrives as `PushEvent::NewEndpoint`, maybe
/// right away from the cache. Switching providers unregisters from the old one.
///
/// An instance is any name the app picks for a registration, e.g. an account's id. Call this on
/// every start, since providers may have changed the endpoint meanwhile.
pub fn register(instance: &str, mut options: RegisterOptions) -> Result<()> {
    ensure_initialized()?;
    if let Some(description) = &mut options.description {
        truncate_to_char_boundary(description, MAX_DESCRIPTION_LEN);
    }
    sys::register(instance, options)
}

/// Unregisters `instance` and forgets it. Unregistering an instance that isn't registered does nothing.
pub fn unregister(instance: &str) -> Result<()> {
    ensure_initialized()?;
    sys::unregister(instance)
}

/// The saved registration for `instance`, if any.
pub fn get_registration(instance: &str) -> Option<Registration> {
    ensure_initialized().ok()?;
    sys::get_registration(instance)
}

/// Fails unless `init` succeeded.
fn ensure_initialized() -> Result<()> {
    if !sys::SUPPORTED {
        return Err(Error::Unsupported);
    }
    if !IS_INITIALIZED.load(Ordering::SeqCst) {
        return Err(Error::NotInitialized);
    }
    Ok(())
}

/// Hands `event` to the app's handler, on this thread. Backends call it for every event.
pub(crate) fn emit(event: PushEvent) {
    let handler = lock(&HANDLER).clone();
    match handler {
        // A panic mustn't unwind into the OS callback that brought the event.
        Some(handler) => {
            if catch_panic(|| handler(event)).is_none() {
                log_error!("the push event handler panicked");
            }
        }
        None => log_warn!("dropped a push event that came without a handler: {event:?}"),
    }
}

/// Shortens `text` to at most `max_len` bytes, without splitting a character.
fn truncate_to_char_boundary(text: &mut String, max_len: usize) {
    if text.len() > max_len {
        let end = (0..=max_len)
            .rev()
            .find(|&end| text.is_char_boundary(end))
            .unwrap_or(0);
        text.truncate(end);
    }
}

/// Locks `mutex`, even if a panic poisoned it.
pub(crate) fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `job` and returns its result, or `None` if it panicked. A panic from dropping that
/// panic's payload is caught too, and its own payload is leaked, so this can't recurse.
pub(crate) fn catch_panic<R>(job: impl FnOnce() -> R) -> Option<R> {
    match catch_unwind(AssertUnwindSafe(job)) {
        Ok(value) => Some(value),
        Err(payload) => {
            if let Err(nested) = catch_unwind(AssertUnwindSafe(move || drop(payload))) {
                std::mem::forget(nested);
            }
            None
        }
    }
}

// Apps hand events and messages to other threads, e.g. to finish a message's work there.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PushEvent>();
    assert_send_sync::<PushMessage>();
    assert_send_sync::<Hold>();
    assert_send_sync::<Error>();
};
