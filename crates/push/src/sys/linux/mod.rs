//! The Linux backend: UnifiedPush over D-Bus (DBUS_0.3.0) to any distributor on the session bus,
//! e.g. KUnifiedPush. See `unsupported.rs` for what each item does.
//!
//! The app owns its `app_id` on the session bus and serves `org.unifiedpush.Connector2` there, which
//! distributors call with endpoints and messages. A D-Bus service file lets the bus start the app
//! with `--background-launch` when a distributor calls it while it isn't running.
//!
//! zbus runs distributors' calls on the executor that also reads the connection, so they never
//! block: they queue their events for a thread of ours, which runs the app's handler. That handler
//! may call back into the crate, whose blocking D-Bus calls would hang zbus's executor.
//!
//! A distributor that isn't on the bus may only not have started yet: KUnifiedPush, for one, starts
//! with the session and can't be D-Bus activated. So a missing distributor keeps its registrations,
//! and `register` sends `Register` once it shows up. Only the distributor unregisters an instance,
//! and only the app moves one to another distributor, by naming it in `register`.

mod service_file;

use std::{
    collections::HashMap,
    env, fmt,
    future::poll_fn,
    io,
    path::PathBuf,
    pin::Pin,
    sync::{mpsc, Arc, Mutex, OnceLock},
    thread,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use zbus::{
    blocking::{connection, fdo::DBusProxy, Connection},
    export::futures_core::Stream,
    fdo::{RequestNameFlags, RequestNameReply},
    message::{self, Flags},
    names::WellKnownName,
    zvariant::{OwnedValue, Value},
    MatchRule, Message, MessageStream,
};

use crate::{
    hold::Hold,
    lock,
    state::{SavedProvider, SavedProviderKind, StateFile},
    webpush::{generate_token, WebPushKeys},
    Endpoint, Error, Provider, ProviderKind, PushEvent, PushMessage, RegisterOptions, Registration,
    Result,
};

pub(crate) const SUPPORTED: bool = true;

const CONNECTOR_PATH: &str = "/org/unifiedpush/Connector";
const DISTRIBUTOR_PATH: &str = "/org/unifiedpush/Distributor";
const DISTRIBUTOR_INTERFACE: &str = "org.unifiedpush.Distributor2";
/// Every distributor's bus name starts with this, then names the distributor.
const DISTRIBUTOR_PREFIX: &str = "org.unifiedpush.Distributor.";
/// Names the user's distributor: its bus name as the spec says, or what follows the prefix as
/// KUnifiedPush reads it.
const DISTRIBUTOR_VARIABLE: &str = "UNIFIEDPUSH_DISTRIBUTOR";
/// D-Bus's own default. A distributor answers `Register` once its server has.
const METHOD_TIMEOUT: Duration = Duration::from_secs(25);
/// The longest endpoint the spec allows.
const MAX_ENDPOINT_LEN: usize = 1000;

const REGISTRATION_SUCCEEDED: &str = "REGISTRATION_SUCCEEDED";
const REGISTRATION_FAILED: &str = "REGISTRATION_FAILED";

static BACKEND: OnceLock<Backend> = OnceLock::new();

pub(crate) fn init(app_id: &str) -> Result<()> {
    // zbus's executor is unknown until we connect, so this connects on a thread of its own.
    let backend = on_own_thread(|| Backend::start(app_id))?;
    BACKEND.set(backend).map_err(|_| Error::AlreadyInitialized)
}

pub(crate) fn get_providers() -> Result<Vec<Provider>> {
    let backend = get_backend()?;
    let distributors = backend.blocking(list_distributors)?;
    Ok(distributors.iter().map(|name| get_provider(name)).collect())
}

pub(crate) fn register(instance: &str, options: RegisterOptions) -> Result<()> {
    let backend = get_backend()?;
    let available = backend.blocking(list_distributors)?;
    backend.register(instance, options, &available)
}

pub(crate) fn unregister(instance: &str) -> Result<()> {
    let backend = get_backend()?;
    let removed = {
        let mut pending = lock(&backend.shared.pending);
        let mut file = backend.shared.load()?;
        let removed = file.instances.remove(instance);
        if removed.is_some() {
            file.save()?;
        }
        pending.remove(instance);
        removed
    };
    // Forgotten first, so the distributor's confirmation isn't taken for it dropping the instance.
    if let Some(saved) = removed {
        let distributor = &saved.provider.id;
        let sent =
            backend.blocking(|connection| send_unregister(connection, distributor, &saved.token));
        if let Err(error) = sent {
            log_warn!("couldn't unregister {instance} from {distributor}: {error}");
        }
    }
    Ok(())
}

pub(crate) fn get_registration(instance: &str) -> Option<Registration> {
    let backend = BACKEND.get()?;
    let _pending = lock(&backend.shared.pending);
    let file = backend.shared.load().ok()?;
    let saved = file.instances.get(instance)?;
    Some(Registration {
        provider: (&saved.provider).into(),
        endpoint: saved.get_endpoint(),
    })
}

fn get_backend() -> Result<&'static Backend> {
    BACKEND.get().ok_or(Error::NotInitialized)
}

/// `$XDG_DATA_HOME`, or its default.
fn get_data_home() -> Option<PathBuf> {
    env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        // The XDG spec says to ignore a relative path.
        .filter(|dir| dir.is_absolute())
        .or_else(|| {
            // It reads `HOME`, then the user database.
            #[allow(deprecated)]
            let home = env::home_dir()?;
            Some(home.join(".local/share")).filter(|dir| dir.is_absolute())
        })
}

/// What the state file keeps for an instance.
#[derive(Serialize, Deserialize)]
struct Instance {
    /// The distributor it's registered with.
    provider: SavedProvider,
    /// The connection token the distributor knows it by.
    token: String,
    keys: WebPushKeys,
    /// The endpoint the distributor gave last.
    endpoint: Option<String>,
    /// What `register` sent last, to send again once the distributor shows up.
    description: Option<String>,
    vapid: Option<String>,
}

impl Instance {
    fn get_endpoint(&self) -> Option<Endpoint> {
        let url = self.endpoint.clone()?;
        Some(self.keys.build_endpoint(url))
    }
}

/// What this process still has to do for an instance.
#[derive(Default)]
struct Pending {
    /// The app asked for the endpoint, and hasn't been given one since.
    endpoint: bool,
    /// `Register` waits for the distributor to show up on the bus.
    distributor: bool,
    /// The token of a `Register` that's waiting for its answer. Another one for it would only
    /// make some distributors register it twice with their server.
    registering: Option<String>,
}

/// A `Register` call to send.
#[derive(Clone)]
struct RegisterCall {
    distributor: String,
    token: String,
    description: Option<String>,
    vapid: Option<String>,
}

impl RegisterCall {
    fn new(saved: &Instance) -> Self {
        Self {
            distributor: saved.provider.id.clone(),
            token: saved.token.clone(),
            description: saved.description.clone(),
            vapid: saved.vapid.clone(),
        }
    }
}

/// What the connection's served object and our threads share.
struct Shared {
    /// The state file. Other processes of the app may change it too, so it's read for every use.
    path: PathBuf,
    /// Held while the state is read, changed and saved, and while events are queued, so they're
    /// queued in the order the changes happened.
    pending: Mutex<HashMap<String, Pending>>,
    /// Hands events to the thread that runs the app's handler.
    events: mpsc::Sender<PushEvent>,
}

impl Shared {
    /// The saved state. The caller holds `pending`.
    fn load(&self) -> Result<StateFile<Instance>> {
        StateFile::load(self.path.clone())
    }

    fn queue(&self, event: PushEvent) {
        if self.events.send(event).is_err() {
            log_error!("dropped a push event: its thread is gone");
        }
    }

    /// The saved state, with the instance that `token` belongs to, if it's known.
    fn find(&self, token: &str, what: &str) -> Option<(StateFile<Instance>, String)> {
        let file = match self.load() {
            Ok(file) => file,
            Err(error) => {
                log_error!("dropped a UnifiedPush {what}: {error}");
                return None;
            }
        };
        let instance = file
            .instances
            .iter()
            .find(|(_, saved)| saved.token == token)
            .map(|(instance, _)| instance.clone());
        match instance {
            Some(instance) => Some((file, instance)),
            None => {
                // The spec says to ignore it, e.g. a confirmation for an instance we forgot.
                log_info!("ignoring a UnifiedPush {what} with an unknown token");
                None
            }
        }
    }

    fn receive_message(&self, token: &str, message: Vec<u8>) {
        let _pending = lock(&self.pending);
        let Some((file, instance)) = self.find(token, "message") else {
            return;
        };
        let data = file.instances[&instance].keys.decrypt_or_raw(message);
        // Nothing holds a desktop app's process: it runs until the app quits.
        let message = PushMessage::new(Some(instance), data, Hold::none());
        self.queue(PushEvent::Message(message));
    }

    fn receive_endpoint(&self, token: &str, url: String) {
        let mut pending = lock(&self.pending);
        let Some((mut file, instance)) = self.find(token, "endpoint") else {
            return;
        };
        let Some(saved) = file.instances.get_mut(&instance) else {
            return;
        };
        let is_new = saved.endpoint.as_deref() != Some(url.as_str());
        let endpoint = saved.keys.build_endpoint(url.clone());
        if is_new {
            saved.endpoint = Some(url);
            if let Err(error) = file.save() {
                log_error!("couldn't save {instance}'s push endpoint: {error}");
            }
        }
        let flags = pending.entry(instance.clone()).or_default();
        flags.distributor = false;
        if is_new || flags.endpoint {
            flags.endpoint = false;
            self.queue(PushEvent::NewEndpoint {
                instance,
                endpoint,
                hold: Hold::none(),
            });
        }
    }

    fn receive_unregistered(&self, token: &str) {
        let mut pending = lock(&self.pending);
        let Some((mut file, instance)) = self.find(token, "unregistration") else {
            return;
        };
        file.instances.remove(&instance);
        pending.remove(&instance);
        if let Err(error) = file.save() {
            log_error!("couldn't forget {instance}'s push registration: {error}");
        }
        self.queue(PushEvent::Unregistered {
            instance,
            hold: Hold::none(),
        });
    }

    /// Notes that `call` for `instance` got its answer, and reports `error`, unless a later
    /// `register` replaced the call. With `retry`, it's sent again once the distributor starts.
    fn finish_register(&self, instance: &str, call: &RegisterCall, error: Option<(Error, bool)>) {
        let mut pending = lock(&self.pending);
        if let Some(flags) = pending.get_mut(instance) {
            if flags.registering.as_ref() == Some(&call.token) {
                flags.registering = None;
            }
        }
        let Some((error, retry)) = error else {
            return;
        };
        let is_current = self.load().is_ok_and(|file| {
            file.instances.get(instance).is_some_and(|saved| {
                saved.token == call.token && saved.provider.id == call.distributor
            })
        });
        if !is_current {
            return;
        }
        if retry {
            pending.entry(instance.to_owned()).or_default().distributor = true;
        }
        self.queue(PushEvent::RegistrationFailed {
            instance: instance.to_owned(),
            error,
        });
    }
}

/// `org.unifiedpush.Connector2`, which distributors call. They don't wait for its answers.
struct Connector {
    shared: Arc<Shared>,
}

/// A call's arguments and answer: `a{sv}`.
type Args = HashMap<String, OwnedValue>;
type Answer = HashMap<String, Value<'static>>;

#[zbus::interface(name = "org.unifiedpush.Connector2")]
impl Connector {
    fn message(&self, mut args: Args) -> Answer {
        // The distributor acknowledges the message to its server once it gets the id back. That's
        // also right for a token we don't know, so the server doesn't keep sending it.
        let mut answer = Answer::new();
        if let Some(id) = take_string(&mut args, "id") {
            answer.insert("id".to_owned(), Value::from(id));
        }
        match (
            take_string(&mut args, "token"),
            take_bytes(&mut args, "message"),
        ) {
            (Some(token), Some(message)) => self.shared.receive_message(&token, message),
            _ => log_warn!("ignoring a UnifiedPush message without a token or a payload"),
        }
        answer
    }

    fn new_endpoint(&self, mut args: Args) -> Answer {
        match (
            take_string(&mut args, "token"),
            take_string(&mut args, "endpoint"),
        ) {
            (Some(token), Some(endpoint)) if is_endpoint(&endpoint) => {
                self.shared.receive_endpoint(&token, endpoint);
            }
            _ => log_warn!("ignoring a UnifiedPush endpoint without a token or a valid URL"),
        }
        Answer::new()
    }

    fn unregistered(&self, mut args: Args) -> Answer {
        match take_string(&mut args, "token") {
            Some(token) => self.shared.receive_unregistered(&token),
            None => log_warn!("ignoring a UnifiedPush unregistration without a token"),
        }
        Answer::new()
    }
}

/// The backend, once `init` connected.
#[derive(Clone)]
struct Backend {
    app_id: String,
    connection: Connection,
    shared: Arc<Shared>,
    /// Whether zbus runs on async-io, whose blocking calls work on any thread.
    async_io: bool,
}

impl Backend {
    /// Connects to the session bus as `app_id`, ready for distributors' calls. Blocks.
    fn start(app_id: &str) -> Result<Self> {
        let name = WellKnownName::try_from(app_id)
            .map_err(|_| Error::Platform(format!("{app_id} isn't a valid D-Bus name")))?;
        let path = get_data_home()
            .ok_or_else(|| Error::Platform("couldn't find the user's data folder".to_owned()))?
            .join("robius-push")
            .join(app_id)
            .join("state.json");
        let (events, received) = mpsc::channel();
        let shared = Arc::new(Shared {
            path,
            pending: Mutex::default(),
            events,
        });
        // Started first, since distributors may call as soon as we own the name. It ends once
        // nothing can send it events anymore.
        thread::Builder::new()
            .name("robius-push-events".to_owned())
            .spawn(move || {
                for event in received {
                    crate::emit(event);
                }
            })?;
        // The object is served before the name is ours, so a call the bus started us for finds it.
        let connector = Connector {
            shared: shared.clone(),
        };
        let connection = connection::Builder::session()
            .and_then(|builder| {
                builder
                    .method_timeout(METHOD_TIMEOUT)
                    .serve_at(CONNECTOR_PATH, connector)?
                    .build()
            })
            .map_err(|error| {
                Error::Platform(format!(
                    "couldn't connect to the D-Bus session bus: {error}"
                ))
            })?;
        // The newest process of the app gets the pushes: one the user starts takes the name from
        // one the bus started for a push, which gets it back if the newer one quits first.
        let flags = RequestNameFlags::AllowReplacement | RequestNameFlags::ReplaceExisting;
        match connection.request_name_with_flags(name, flags) {
            Ok(RequestNameReply::InQueue) => {
                log_info!("another process owns {app_id}, and gets its pushes until it quits");
            }
            Ok(_) => {}
            Err(error) => {
                let _ = connection.close();
                return Err(Error::Platform(format!(
                    "couldn't take the D-Bus name {app_id}: {error}"
                )));
            }
        }
        let backend = Self {
            app_id: app_id.to_owned(),
            async_io: !connection.inner().executor().is_empty(),
            connection,
            shared,
        };
        if let Err(error) = backend.watch_distributors() {
            log_error!("can't tell when UnifiedPush distributors start: {error}");
        }
        service_file::install(&backend.connection, app_id);
        Ok(backend)
    }

    /// Runs `f`, which makes blocking D-Bus calls, here if zbus runs on async-io, else on a thread
    /// of its own. With zbus's `tokio` feature, which any crate in the app may turn on, its blocking
    /// calls panic on a thread that runs tokio's tasks, and apps may call us from one.
    fn blocking<T: Send>(&self, f: impl FnOnce(&Connection) -> Result<T> + Send) -> Result<T> {
        if self.async_io {
            f(&self.connection)
        } else {
            on_own_thread(|| f(&self.connection))
        }
    }

    fn register(
        &self,
        instance: &str,
        options: RegisterOptions,
        available: &[String],
    ) -> Result<()> {
        let RegisterOptions {
            provider,
            description,
            vapid_public_key,
            ..
        } = options;
        let is_available = |id: &str| available.iter().any(|name| name == id);
        let (call, replaced) = {
            let mut pending = lock(&self.shared.pending);
            let mut file = self.shared.load()?;
            let saved_id = file
                .instances
                .get(instance)
                .map(|saved| saved.provider.id.clone());
            // The saved one counts even while it isn't on the bus: it may not have started yet.
            let distributor = match (provider, saved_id) {
                (Some(id), saved_id) if is_available(&id) || saved_id.as_ref() == Some(&id) => id,
                (Some(_), _) => return Err(Error::UnknownProvider),
                (None, Some(saved_id)) => saved_id,
                (None, None) => available.first().cloned().ok_or(Error::NoProvider)?,
            };
            let mut replaced = None;
            let mut saved = match file.instances.remove(instance) {
                Some(saved) if saved.provider.id == distributor => saved,
                // A new token for the new distributor. The old one keeps sending to the old token
                // until it hears, and that's ignored then.
                Some(old) => {
                    replaced = Some((old.provider.id, old.token));
                    Instance {
                        provider: get_saved_provider(&distributor),
                        token: generate_token()?,
                        keys: old.keys,
                        endpoint: None,
                        description: None,
                        vapid: None,
                    }
                }
                None => Instance {
                    provider: get_saved_provider(&distributor),
                    token: generate_token()?,
                    keys: WebPushKeys::generate()?,
                    endpoint: None,
                    description: None,
                    vapid: None,
                },
            };
            saved.description = description;
            saved.vapid = vapid_public_key;
            let call = RegisterCall::new(&saved);
            let cached = saved.get_endpoint();
            file.instances.insert(instance.to_owned(), saved);
            file.save()?;

            let flags = pending.entry(instance.to_owned()).or_default();
            flags.endpoint = cached.is_none();
            if let Some(endpoint) = cached {
                self.shared.queue(PushEvent::NewEndpoint {
                    instance: instance.to_owned(),
                    endpoint,
                    hold: Hold::none(),
                });
            }
            flags.distributor = !is_available(&distributor);
            let call = if flags.distributor {
                // Still registered there, as far as we know. `Register` goes out once it starts.
                self.shared.queue(PushEvent::RegistrationFailed {
                    instance: instance.to_owned(),
                    error: Error::ProviderUnavailable,
                });
                None
            } else if flags.registering.as_ref() == Some(&call.token) {
                // Its answer comes, and the endpoint after it.
                None
            } else {
                flags.registering = Some(call.token.clone());
                Some(call)
            };
            (call, replaced)
        };
        if let Some((distributor, token)) = replaced {
            let sent =
                self.blocking(|connection| send_unregister(connection, &distributor, &token));
            if let Err(error) = sent {
                log_warn!("couldn't unregister {instance} from {distributor}: {error}");
            }
        }
        if let Some(call) = call {
            self.spawn_register(instance.to_owned(), call);
        }
        Ok(())
    }

    /// Sends `Register` on a thread of its own, since the distributor may first have to reach its
    /// server, and reports a failure as `PushEvent::RegistrationFailed`.
    fn spawn_register(&self, instance: String, call: RegisterCall) {
        let backend = self.clone();
        let (failed_instance, failed_call) = (instance.clone(), call.clone());
        let sent = thread::Builder::new()
            .name("robius-push-register".to_owned())
            .spawn(move || {
                let error = backend.send_register(&call).err();
                if let Some((error, _)) = &error {
                    log_warn!(
                        "couldn't register {instance} with {}: {error}",
                        call.distributor
                    );
                }
                backend.shared.finish_register(&instance, &call, error);
            });
        if let Err(error) = sent {
            log_error!("couldn't start a thread to register with a push service: {error}");
            let error = Error::Platform(format!("couldn't start registering: {error}"));
            let failed = Some((error, false));
            self.shared
                .finish_register(&failed_instance, &failed_call, failed);
        }
    }

    /// Sends `Register` and waits for its answer. An error comes with whether to send it again once
    /// the distributor starts.
    fn send_register(&self, call: &RegisterCall) -> std::result::Result<(), (Error, bool)> {
        let mut args: HashMap<&str, Value<'_>> = HashMap::new();
        args.insert("service", Value::from(self.app_id.as_str()));
        args.insert("token", Value::from(call.token.as_str()));
        if let Some(description) = &call.description {
            args.insert("description", Value::from(description.as_str()));
        }
        if let Some(vapid) = &call.vapid {
            args.insert("vapid", Value::from(vapid.as_str()));
        }
        let reply = self
            .connection
            .call_method(
                Some(call.distributor.as_str()),
                DISTRIBUTOR_PATH,
                Some(DISTRIBUTOR_INTERFACE),
                "Register",
                &(args,),
            )
            .map_err(|error| get_call_error(&error))?;
        let mut answer = reply
            .body()
            .deserialize::<Args>()
            .map_err(|_| (get_unknown_answer_error(), false))?;
        match take_string(&mut answer, "success").as_deref() {
            // The distributor calls `NewEndpoint`, maybe already did.
            Some(REGISTRATION_SUCCEEDED) => Ok(()),
            Some(REGISTRATION_FAILED) => {
                let reason = take_string(&mut answer, "reason");
                Err((get_reason_error(reason.as_deref()), false))
            }
            _ => Err((get_unknown_answer_error(), false)),
        }
    }

    /// Watches distributors start, to send `Register` for instances waiting for them.
    fn watch_distributors(&self) -> Result<()> {
        let failed = |error: zbus::Error| Error::Platform(error.to_string());
        let rule = MatchRule::builder()
            .msg_type(message::Type::Signal)
            .sender("org.freedesktop.DBus")
            .and_then(|rule| rule.interface("org.freedesktop.DBus"))
            .and_then(|rule| rule.member("NameOwnerChanged"))
            .and_then(|rule| rule.arg0ns(DISTRIBUTOR_PREFIX.trim_end_matches('.')))
            .map_err(failed)?
            .build();
        let mut changes = zbus::block_on(MessageStream::for_match_rule(
            rule,
            self.connection.inner(),
            None,
        ))
        .map_err(failed)?;
        let backend = self.clone();
        let watch = move || {
            // zbus runs this, since with tokio it may only read the socket while some thread is
            // inside its `block_on`. The stream gets dropped in there as well.
            zbus::block_on(async move {
                while let Some(change) = poll_fn(|cx| Pin::new(&mut changes).poll_next(cx)).await {
                    let Ok(change) = change else {
                        continue;
                    };
                    let Ok((name, _, new_owner)) =
                        change.body().deserialize::<(String, String, String)>()
                    else {
                        continue;
                    };
                    if !new_owner.is_empty() && is_distributor(&name) {
                        backend.distributor_started(&name);
                    }
                }
            });
        };
        thread::Builder::new()
            .name("robius-push-distributors".to_owned())
            .spawn(watch)?;
        Ok(())
    }

    fn distributor_started(&self, name: &str) {
        let calls: Vec<(String, RegisterCall)> = {
            let mut pending = lock(&self.shared.pending);
            let file = match self.shared.load() {
                Ok(file) => file,
                Err(error) => return log_error!("couldn't read the push state: {error}"),
            };
            pending
                .iter_mut()
                .filter(|(_, flags)| flags.distributor)
                .filter_map(|(instance, flags)| {
                    let saved = file.instances.get(instance)?;
                    if saved.provider.id != name {
                        return None;
                    }
                    flags.distributor = false;
                    flags.registering = Some(saved.token.clone());
                    Some((instance.clone(), RegisterCall::new(saved)))
                })
                .collect()
        };
        for (instance, call) in calls {
            self.spawn_register(instance, call);
        }
    }
}

/// Runs `f` on a thread of its own and waits for it.
fn on_own_thread<T: Send>(f: impl FnOnce() -> Result<T> + Send) -> Result<T> {
    thread::scope(|scope| {
        let thread = thread::Builder::new()
            .name("robius-push-dbus".to_owned())
            .spawn_scoped(scope, f)?;
        thread
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// The distributors on the bus or that it can start: the user's choice first, then ones that run
/// before ones that only could, each by name.
fn list_distributors(connection: &Connection) -> Result<Vec<String>> {
    fn failed(error: impl fmt::Display) -> Error {
        Error::Platform(format!("couldn't list push services: {error}"))
    }
    let proxy = DBusProxy::new(connection).map_err(failed)?;
    let running = proxy.list_names().map_err(failed)?;
    let activatable = proxy.list_activatable_names().map_err(failed)?;
    let chosen = env::var(DISTRIBUTOR_VARIABLE).ok();
    Ok(order_distributors(
        running.iter().map(|name| name.as_str()),
        activatable.iter().map(|name| name.as_str()),
        chosen.as_deref(),
    ))
}

fn order_distributors<'a>(
    running: impl Iterator<Item = &'a str>,
    activatable: impl Iterator<Item = &'a str>,
    chosen: Option<&str>,
) -> Vec<String> {
    let mut running: Vec<&str> = running.filter(|name| is_distributor(name)).collect();
    running.sort_unstable();
    running.dedup();
    let mut activatable: Vec<&str> = activatable
        .filter(|name| is_distributor(name) && !running.contains(name))
        .collect();
    activatable.sort_unstable();
    activatable.dedup();
    let mut distributors: Vec<String> = running
        .into_iter()
        .chain(activatable)
        .map(str::to_owned)
        .collect();
    if let Some(chosen) = chosen.filter(|chosen| !chosen.is_empty()) {
        let full_name = if chosen.starts_with(DISTRIBUTOR_PREFIX) {
            chosen.to_owned()
        } else {
            format!("{DISTRIBUTOR_PREFIX}{chosen}")
        };
        if let Some(index) = distributors.iter().position(|name| *name == full_name) {
            let chosen = distributors.remove(index);
            distributors.insert(0, chosen);
        }
    }
    distributors
}

fn is_distributor(name: &str) -> bool {
    name.strip_prefix(DISTRIBUTOR_PREFIX)
        .is_some_and(|rest| !rest.is_empty())
}

/// The provider for a distributor's bus name, named by what follows the prefix.
fn get_provider(name: &str) -> Provider {
    Provider {
        id: name.to_owned(),
        name: name
            .strip_prefix(DISTRIBUTOR_PREFIX)
            .unwrap_or(name)
            .to_owned(),
        kind: ProviderKind::UnifiedPush,
    }
}

fn get_saved_provider(name: &str) -> SavedProvider {
    let provider = get_provider(name);
    SavedProvider {
        id: provider.id,
        name: provider.name,
        kind: SavedProviderKind::UnifiedPush,
    }
}

/// Sends `Unregister` without waiting for its answer, which is empty anyway, so a hung distributor
/// can't hold up the caller.
fn send_unregister(connection: &Connection, distributor: &str, token: &str) -> Result<()> {
    let mut args: HashMap<&str, Value<'_>> = HashMap::new();
    args.insert("token", Value::from(token));
    Message::method_call(DISTRIBUTOR_PATH, "Unregister")
        .and_then(|call| call.destination(distributor))
        .and_then(|call| call.interface(DISTRIBUTOR_INTERFACE))
        .and_then(|call| call.with_flags(Flags::NoReplyExpected))
        .and_then(|call| call.build(&(args,)))
        .and_then(|call| connection.send(&call))
        .map_err(|error| Error::Platform(format!("couldn't reach the push service: {error}")))
}

/// The error for a `REGISTRATION_FAILED` answer's reason.
fn get_reason_error(reason: Option<&str>) -> Error {
    match reason {
        Some("NETWORK") => Error::Network,
        Some("ACTION_REQUIRED") => Error::ActionRequired,
        Some("VAPID_REQUIRED") => Error::VapidRequired,
        // From a distributor that only serves sandboxed apps.
        Some("UNAUTHORIZED") => {
            Error::Platform("the push service doesn't accept this app".to_owned())
        }
        _ => Error::Platform("the push service couldn't register this app".to_owned()),
    }
}

fn get_unknown_answer_error() -> Error {
    Error::Platform("the push service gave an answer this app doesn't know".to_owned())
}

/// The error for a failed `Register` call, and whether to call again once the distributor starts.
fn get_call_error(error: &zbus::Error) -> (Error, bool) {
    match error {
        zbus::Error::MethodError(name, ..) => match name.as_str() {
            // It isn't on the bus, the bus couldn't start it, or it quit before answering.
            "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.DBus.Error.NoReply" => (Error::ProviderUnavailable, true),
            name if name.starts_with("org.freedesktop.DBus.Error.Spawn.") => {
                (Error::ProviderUnavailable, true)
            }
            // A distributor that only speaks the older `org.unifiedpush.Distributor1`.
            "org.freedesktop.DBus.Error.UnknownMethod"
            | "org.freedesktop.DBus.Error.UnknownInterface"
            | "org.freedesktop.DBus.Error.UnknownObject" => (
                Error::Platform("the push service only supports an older UnifiedPush".to_owned()),
                false,
            ),
            _ => (
                Error::Platform(format!("the push service failed: {error}")),
                false,
            ),
        },
        // Distributors answer once their server has, so this mostly means they couldn't reach it.
        // One may still register later, and then calls `NewEndpoint`.
        zbus::Error::InputOutput(io_error) if io_error.kind() == io::ErrorKind::TimedOut => {
            (Error::Network, false)
        }
        _ => (
            Error::Platform(format!("couldn't reach the push service: {error}")),
            false,
        ),
    }
}

/// Whether `endpoint` follows the spec: a URL of at most 1000 bytes.
fn is_endpoint(endpoint: &str) -> bool {
    let rest = endpoint
        .strip_prefix("https://")
        .or_else(|| endpoint.strip_prefix("http://"));
    endpoint.len() <= MAX_ENDPOINT_LEN
        && rest.is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'))
        && !endpoint
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
}

/// Takes the string at `key`, if there's one.
fn take_string(args: &mut Args, key: &str) -> Option<String> {
    String::try_from(args.remove(key)?).ok()
}

/// Takes the byte array at `key`, if there's one.
fn take_bytes(args: &mut Args, key: &str) -> Option<Vec<u8>> {
    Vec::<u8>::try_from(args.remove(key)?).ok()
}
