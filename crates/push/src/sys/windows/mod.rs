//! The Windows backend: WNS push channels, for apps with package identity (MSIX, or a sparse
//! package). See `unsupported.rs` for what each item does.
//!
//! An app has one channel, whose URI is every instance's endpoint. Raw notifications that arrive
//! while the app runs become messages without an instance, since WNS doesn't say which one they're
//! for. Windows drops those that arrive while the app doesn't run, unless the app has a background
//! task for them, which its package manifest has to declare: the crate doesn't register one.

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{mpsc, Condvar, Mutex, OnceLock, PoisonError},
    thread,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use windows::{
    core::PWSTR,
    Foundation::{EventHandler, EventRegistrationToken, TypedEventHandler},
    Networking::PushNotifications::{
        PushNotificationChannel, PushNotificationChannelManager, PushNotificationReceivedEventArgs,
        PushNotificationType, RawNotification,
    },
    Storage::{ApplicationData, Streams::DataReader},
    Win32::{
        Foundation::{
            APPMODEL_ERROR_NO_PACKAGE, WPN_E_CLOUD_AUTH_UNAVAILABLE, WPN_E_CLOUD_INCAPABLE,
            WPN_E_CLOUD_SERVICE_UNAVAILABLE, WPN_E_INTERNET_INCAPABLE,
            WPN_E_OUTSTANDING_CHANNEL_REQUEST,
        },
        Storage::Packaging::Appx::GetCurrentPackageFullName,
    },
};

use crate::{
    hold::Hold, lock, state::StateFile, Endpoint, Error, Provider, ProviderKind, PushEvent,
    PushMessage, RegisterOptions, Registration, Result,
};

pub(crate) const SUPPORTED: bool = true;

const PROVIDER_ID: &str = "wns";
const PROVIDER_NAME: &str = "Windows Push Notification Services";
/// Windows may change the channel, and it expires after 30 days, so a running app asks for it
/// again daily, as it does on every start.
const REFRESH_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// After a request failed, e.g. while offline, it asks again this soon, so an instance still gets
/// its endpoint shortly after the network is back.
const RETRY_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// A request fails while one from another process of the app waits for its answer, which usually
/// takes a second or two. Then it asks again this often, this many times in all.
const BUSY_DELAY: Duration = Duration::from_secs(2);
const BUSY_ATTEMPTS: u32 = 5;

static BACKEND: OnceLock<Backend> = OnceLock::new();

pub(crate) fn init(_app_id: &str) -> Result<()> {
    // WNS knows the app by its package, not by `app_id`.
    let path = if has_package_identity() {
        Some(get_state_path()?)
    } else {
        None
    };
    let (events, received) = mpsc::channel();
    if path.is_some() {
        // It ends once nothing can send it events anymore.
        thread::Builder::new()
            .name("robius-push-events".to_owned())
            .spawn(move || {
                for event in received {
                    crate::emit(event);
                }
            })?;
    }
    let backend = Backend {
        path,
        inner: Mutex::default(),
        request_failed: Condvar::new(),
        events,
    };
    BACKEND
        .set(backend)
        .map_err(|_| Error::AlreadyInitialized)?;
    let backend = get_backend()?;
    if backend.path.is_some() {
        backend.start();
    }
    Ok(())
}

pub(crate) fn get_providers() -> Result<Vec<Provider>> {
    if get_backend()?.path.is_some() {
        Ok(vec![get_provider()])
    } else {
        Ok(Vec::new())
    }
}

pub(crate) fn register(instance: &str, options: RegisterOptions) -> Result<()> {
    let backend = get_backend()?;
    if backend.path.is_none() {
        return Err(Error::Unsupported);
    }
    if options.provider.is_some_and(|id| id != PROVIDER_ID) {
        return Err(Error::UnknownProvider);
    }
    {
        let mut inner = lock(&backend.inner);
        let mut file = backend.load()?;
        let cached = match file.instances.get(instance) {
            Some(saved) => saved.channel_uri.clone(),
            None => {
                let saved = Instance { channel_uri: None };
                file.instances.insert(instance.to_owned(), saved);
                file.save()?;
                None
            }
        };
        match cached {
            Some(channel_uri) => backend.queue(PushEvent::NewEndpoint {
                instance: instance.to_owned(),
                endpoint: Endpoint::Wns { channel_uri },
                hold: Hold::none(),
            }),
            None => {
                inner.wanting.insert(instance.to_owned());
            }
        }
    }
    // Windows advises asking on every start, since the channel may change.
    backend.request_channel();
    Ok(())
}

pub(crate) fn unregister(instance: &str) -> Result<()> {
    let backend = get_backend()?;
    if backend.path.is_none() {
        return Ok(());
    }
    let mut inner = lock(&backend.inner);
    inner.wanting.remove(instance);
    let mut file = backend.load()?;
    if file.instances.remove(instance).is_none() {
        return Ok(());
    }
    file.save()?;
    if file.instances.is_empty() {
        inner.failed = false;
        // Nothing sent to a closed channel is delivered.
        if let Some((channel, token)) = inner.channel.take() {
            let _ = channel.RemovePushNotificationReceived(token);
            if let Err(error) = channel.Close() {
                log_warn!("couldn't close the WNS channel: {error}");
            }
        }
    }
    Ok(())
}

pub(crate) fn get_registration(instance: &str) -> Option<Registration> {
    let backend = BACKEND.get()?;
    let _inner = lock(&backend.inner);
    let file = backend.load().ok()?;
    let saved = file.instances.get(instance)?;
    Some(Registration {
        provider: get_provider(),
        endpoint: saved
            .channel_uri
            .clone()
            .map(|channel_uri| Endpoint::Wns { channel_uri }),
    })
}

fn get_backend() -> Result<&'static Backend> {
    BACKEND.get().ok_or(Error::NotInitialized)
}

fn get_provider() -> Provider {
    Provider {
        id: PROVIDER_ID.to_owned(),
        name: PROVIDER_NAME.to_owned(),
        kind: ProviderKind::Wns,
    }
}

/// What the state file keeps for an instance.
#[derive(Serialize, Deserialize)]
struct Instance {
    /// The channel URI it was given last.
    channel_uri: Option<String>,
}

#[derive(Default)]
struct Inner {
    /// The channel that raw notifications come through, with its handler's registration.
    channel: Option<(PushNotificationChannel, EventRegistrationToken)>,
    /// Whether a request for the channel waits for its answer. Another one would fail meanwhile,
    /// and the answer serves every instance.
    requesting: bool,
    /// Instances whose app asked for the endpoint, and haven't been given one since.
    wanting: HashSet<String>,
    /// Whether the last request failed, so the next one comes sooner.
    failed: bool,
}

struct Backend {
    /// The state file, if the app has package identity. Without one, WNS can't be used.
    path: Option<PathBuf>,
    /// Held while the state is read, changed and saved, and while events are queued, so they're
    /// queued in the order the changes happened.
    inner: Mutex<Inner>,
    /// Wakes the thread that refreshes the channel when a request failed, to ask again sooner.
    request_failed: Condvar,
    /// Hands events to the thread that runs the app's handler.
    events: mpsc::Sender<PushEvent>,
}

impl Backend {
    /// The saved state. The caller holds `inner`. Other processes of the app may change it too, so
    /// it's read for every use.
    fn load(&self) -> Result<StateFile<Instance>> {
        let path = self.path.clone().ok_or(Error::Unsupported)?;
        StateFile::load(path)
    }

    fn queue(&self, event: PushEvent) {
        if self.events.send(event).is_err() {
            log_error!("dropped a push event: its thread is gone");
        }
    }

    /// Keeps the channel current while the process runs, and gets it now if instances are
    /// registered, so their raw notifications arrive before the app registers them again.
    fn start(&'static self) {
        // A revoked channel needs a new request. Windows 10 2004 added this event; before it, the
        // app only learns of it from its next request.
        let revoked =
            PushNotificationChannelManager::ChannelsRevoked(&EventHandler::new(move |_, _| {
                self.refresh();
                Ok(())
            }));
        if let Err(error) = revoked {
            log_info!("can't hear of revoked WNS channels: {error}");
        }
        let refreshing = thread::Builder::new()
            .name("robius-push-wns-refresh".to_owned())
            .spawn(move || self.keep_refreshing());
        if let Err(error) = refreshing {
            log_warn!("couldn't start a thread to keep the WNS channel current: {error}");
        }
        self.refresh();
    }

    /// Asks for the channel again every day, or sooner after a request failed.
    fn keep_refreshing(&'static self) {
        let mut inner = lock(&self.inner);
        loop {
            let interval = if inner.failed {
                RETRY_INTERVAL
            } else {
                REFRESH_INTERVAL
            };
            let (guard, waited) = self
                .request_failed
                .wait_timeout(inner, interval)
                .unwrap_or_else(PoisonError::into_inner);
            inner = guard;
            // Woken by a failure, it waits the shorter interval from now.
            if waited.timed_out() {
                drop(inner);
                self.refresh();
                inner = lock(&self.inner);
            }
        }
    }

    /// Asks for the channel if any instance is registered.
    fn refresh(&'static self) {
        let has_instances = {
            let _inner = lock(&self.inner);
            match self.load() {
                Ok(file) => !file.instances.is_empty(),
                Err(error) => {
                    log_error!("couldn't read the push state: {error}");
                    false
                }
            }
        };
        if has_instances {
            self.request_channel();
        }
    }

    /// Asks Windows for the app's channel on a thread of its own, since the answer may take a
    /// while, unless a request already waits for one.
    fn request_channel(&'static self) {
        if std::mem::replace(&mut lock(&self.inner).requesting, true) {
            return;
        }
        let spawned = thread::Builder::new()
            .name("robius-push-wns".to_owned())
            .spawn(move || self.finish_request(get_channel()));
        if let Err(error) = spawned {
            log_error!("couldn't start a thread to get a WNS channel: {error}");
            let mut inner = lock(&self.inner);
            inner.requesting = false;
            for instance in std::mem::take(&mut inner.wanting) {
                self.queue(PushEvent::RegistrationFailed {
                    instance,
                    error: Error::Platform(format!(
                        "couldn't start getting a WNS channel: {error}"
                    )),
                });
            }
        }
    }

    /// Gives the channel's URI to every instance that doesn't have it or asked for it, or tells
    /// those that asked why there's none.
    fn finish_request(&'static self, channel: windows::core::Result<PushNotificationChannel>) {
        let channel = channel.and_then(|channel| Ok((channel.Uri()?.to_string_lossy(), channel)));
        let mut inner = lock(&self.inner);
        inner.requesting = false;
        let wanting = std::mem::take(&mut inner.wanting);
        let file = self.load();
        let (channel_uri, channel) = match channel {
            Ok(channel) => channel,
            Err(error) => {
                log_warn!("couldn't get a WNS channel: {error}");
                inner.failed = true;
                self.request_failed.notify_all();
                // Those unregistered meanwhile don't hear of it.
                let is_registered = |instance: &String| {
                    file.as_ref()
                        .map_or(true, |file| file.instances.contains_key(instance))
                };
                for instance in wanting.into_iter().filter(is_registered) {
                    self.queue(PushEvent::RegistrationFailed {
                        instance,
                        error: get_channel_error(&error),
                    });
                }
                return;
            }
        };
        inner.failed = false;
        if file.as_ref().is_ok_and(|file| file.instances.is_empty()) {
            // Every instance unregistered meanwhile.
            let _ = channel.Close();
            return;
        }
        self.hook(&mut inner, channel);
        let mut file = match file {
            Ok(file) => file,
            Err(error) => {
                log_error!("couldn't read the push state: {error}");
                for instance in wanting {
                    self.queue(PushEvent::RegistrationFailed {
                        instance,
                        error: Error::Platform(format!("couldn't read the push state: {error}")),
                    });
                }
                return;
            }
        };
        let mut changed = false;
        for (instance, saved) in &mut file.instances {
            let is_new = saved.channel_uri.as_deref() != Some(channel_uri.as_str());
            if is_new {
                saved.channel_uri = Some(channel_uri.clone());
                changed = true;
            }
            if is_new || wanting.contains(instance) {
                self.queue(PushEvent::NewEndpoint {
                    instance: instance.clone(),
                    endpoint: Endpoint::Wns {
                        channel_uri: channel_uri.clone(),
                    },
                    hold: Hold::none(),
                });
            }
        }
        if changed {
            if let Err(error) = file.save() {
                log_error!("couldn't save the WNS channel: {error}");
            }
        }
    }

    /// Makes `channel` the one whose raw notifications reach the app.
    fn hook(&'static self, inner: &mut Inner, channel: PushNotificationChannel) {
        let handler =
            TypedEventHandler::new(move |_, args: &Option<PushNotificationReceivedEventArgs>| {
                if let Some(args) = args {
                    if let Err(error) = self.receive(args) {
                        log_error!("couldn't read a raw notification: {error}");
                    }
                }
                Ok(())
            });
        // The new handler comes before the old one goes, so no notification is missed meanwhile.
        match channel.PushNotificationReceived(&handler) {
            Ok(token) => {
                if let Some((old, old_token)) = inner.channel.replace((channel, token)) {
                    let _ = old.RemovePushNotificationReceived(old_token);
                }
            }
            Err(error) => log_error!("can't receive raw notifications: {error}"),
        }
    }

    /// Hands a raw notification to the app. Windows shows the other kinds itself.
    fn receive(&self, args: &PushNotificationReceivedEventArgs) -> windows::core::Result<()> {
        if args.NotificationType()? != PushNotificationType::Raw {
            return Ok(());
        }
        let data = get_bytes(&args.RawNotification()?)?;
        // Handled, so Windows doesn't also start a background task the app may have for it.
        args.SetCancel(true)?;
        // Nothing holds a desktop app's process: it runs until the app quits.
        let message = PushMessage::new(None, data, Hold::none());
        self.queue(PushEvent::Message(message));
        Ok(())
    }
}

/// Asks Windows for the app's channel and waits for the answer, also while another process of
/// the app waits for one.
fn get_channel() -> windows::core::Result<PushNotificationChannel> {
    let mut attempts = 1;
    loop {
        let channel =
            PushNotificationChannelManager::CreatePushNotificationChannelForApplicationAsync()
                .and_then(|request| request.get());
        match channel {
            Err(error)
                if error.code() == WPN_E_OUTSTANDING_CHANNEL_REQUEST
                    && attempts < BUSY_ATTEMPTS =>
            {
                attempts += 1;
                thread::sleep(BUSY_DELAY);
            }
            channel => return channel,
        }
    }
}

/// A raw notification's payload: its bytes since Windows 10 2004, else the text Windows made of it.
fn get_bytes(raw: &RawNotification) -> windows::core::Result<Vec<u8>> {
    let Ok(buffer) = raw.ContentBytes() else {
        return Ok(raw.Content()?.to_string_lossy().into_bytes());
    };
    let mut bytes = vec![0; buffer.Length()? as usize];
    if !bytes.is_empty() {
        DataReader::FromBuffer(&buffer)?.ReadBytes(&mut bytes)?;
    }
    Ok(bytes)
}

/// The error for a failed channel request.
fn get_channel_error(error: &windows::core::Error) -> Error {
    match error.code() {
        WPN_E_INTERNET_INCAPABLE
        | WPN_E_CLOUD_INCAPABLE
        | WPN_E_CLOUD_SERVICE_UNAVAILABLE
        | WPN_E_CLOUD_AUTH_UNAVAILABLE => Error::Network,
        _ => Error::Platform(format!("couldn't get a WNS channel: {error}")),
    }
}

fn has_package_identity() -> bool {
    let mut len = 0;
    // SAFETY: with no buffer, it only writes the length it needs.
    let error = unsafe { GetCurrentPackageFullName(&mut len, PWSTR::null()) };
    error != APPMODEL_ERROR_NO_PACKAGE
}

/// Where the state is saved: in the package's local app data, which Windows deletes with the app.
fn get_state_path() -> Result<PathBuf> {
    let folder = ApplicationData::Current()
        .and_then(|data| data.LocalFolder())
        .and_then(|folder| folder.Path())
        .map_err(|error| {
            Error::Platform(format!("couldn't find the app's data folder: {error}"))
        })?;
    Ok(PathBuf::from(folder.to_os_string())
        .join("robius-push")
        .join("state.json"))
}
