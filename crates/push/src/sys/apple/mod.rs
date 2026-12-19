//! The Apple backend (iOS and macOS): APNs. UIKit and AppKit hand the device token and pushes
//! only to the app delegate, so `hooks` adds the remote notification methods to its class at
//! runtime. The device has one token, which every instance shares. See `unsupported.rs` for what
//! each item does.

mod environment;
mod hooks;
mod message;

use std::{
    collections::{btree_map::Entry, BTreeSet},
    path::{Path, PathBuf},
    sync::{Mutex, Once, OnceLock},
    time::Instant,
};

use objc2::{rc::autoreleasepool, runtime::AnyObject};
use objc2_foundation::{
    NSBundle, NSFileManager, NSNumber, NSSearchPathDirectory, NSSearchPathDomainMask, NSURL,
};
use serde::{Deserialize, Serialize};

use crate::{
    hold::Hold,
    lock,
    state::{build_registration, SavedApnsEnvironment, SavedEndpoint, SavedProvider, StateFile},
    Endpoint, Error, Provider, ProviderKind, PushEvent, PushMessage, RegisterOptions, Registration,
    Result,
};

pub(crate) const SUPPORTED: bool = true;

/// The `Provider::id` of APNs, the one provider here.
const APNS_ID: &str = "apns";

/// What the state file keeps for an instance.
#[derive(Serialize, Deserialize)]
struct SavedInstance {
    provider: SavedProvider,
    /// The endpoint the app last got for it.
    endpoint: Option<SavedEndpoint>,
}

struct Backend {
    /// The app's bundle id, which APNs takes as the topic of its pushes.
    topic: String,
    environment: SavedApnsEnvironment,
    state: StateFile<SavedInstance>,
    /// Instances that asked for their endpoint since APNs last answered.
    awaiting: BTreeSet<String>,
}

static BACKEND: Mutex<Option<Backend>> = Mutex::new(None);
/// When `init` ran, which for a push that launched the app is about when its time started.
static INIT_TIME: OnceLock<Instant> = OnceLock::new();

pub(crate) fn init(app_id: &str) -> Result<()> {
    autoreleasepool(|_| {
        // An extension can't register with APNs, and its pushes go to the app.
        if is_app_extension() {
            return Ok(());
        }
        let path = get_state_path(app_id)?;
        let state = StateFile::load(path.clone()).unwrap_or_else(|error| {
            log_error!(
                "couldn't read the push state at {}, so starting without it: {error}",
                path.display()
            );
            StateFile::empty(path)
        });
        let topic = NSBundle::mainBundle()
            .bundleIdentifier()
            .map_or_else(|| app_id.to_owned(), |id| id.to_string());
        *lock(&BACKEND) = Some(Backend {
            topic,
            environment: environment::get(),
            state,
            awaiting: BTreeSet::new(),
        });
        let _ = INIT_TIME.set(Instant::now());
        hooks::install();
        Ok(())
    })
}

pub(crate) fn get_providers() -> Result<Vec<Provider>> {
    if is_app_extension() {
        return Ok(Vec::new());
    }
    Ok(vec![build_provider()])
}

pub(crate) fn register(instance: &str, options: RegisterOptions) -> Result<()> {
    if is_app_extension() {
        return Err(Error::Unsupported);
    }
    if options.provider.as_deref().is_some_and(|id| id != APNS_ID) {
        return Err(Error::UnknownProvider);
    }
    {
        let mut backend = lock(&BACKEND);
        let backend = backend.as_mut().ok_or(Error::NotInitialized)?;
        if let Entry::Vacant(entry) = backend.state.instances.entry(instance.to_owned()) {
            entry.insert(SavedInstance {
                provider: SavedProvider::from(&build_provider()),
                endpoint: None,
            });
            save(&backend.state);
        }
        backend.awaiting.insert(instance.to_owned());
    }
    // Apple asks apps to register on every launch, and APNs answers every time, even when the
    // token didn't change.
    hooks::request(hooks::Request::Register);
    Ok(())
}

pub(crate) fn unregister(instance: &str) -> Result<()> {
    if is_app_extension() {
        return Ok(());
    }
    let is_last = {
        let mut backend = lock(&BACKEND);
        let Some(backend) = backend.as_mut() else {
            return Ok(());
        };
        backend.awaiting.remove(instance);
        if backend.state.instances.remove(instance).is_none() {
            return Ok(());
        }
        save(&backend.state);
        backend.state.instances.is_empty()
    };
    // The others still use the device's token.
    if is_last {
        hooks::request(hooks::Request::Unregister);
    }
    Ok(())
}

pub(crate) fn get_registration(instance: &str) -> Option<Registration> {
    let backend = lock(&BACKEND);
    let saved = backend.as_ref()?.state.instances.get(instance)?;
    Some(build_registration(&saved.provider, saved.endpoint.as_ref()))
}

/// APNs gave the device's token, as lowercase hex: every instance whose endpoint it changes gets
/// the new one, and so does every instance that asked for it.
fn on_token(token: String) {
    let events = {
        let mut backend = lock(&BACKEND);
        let Some(backend) = backend.as_mut() else {
            return;
        };
        let endpoint = SavedEndpoint::Apns {
            token,
            environment: backend.environment,
            topic: backend.topic.clone(),
        };
        let awaiting = std::mem::take(&mut backend.awaiting);
        let mut is_changed = false;
        let mut events = Vec::new();
        for (instance, saved) in &mut backend.state.instances {
            let is_new = saved.endpoint.as_ref() != Some(&endpoint);
            if is_new {
                saved.endpoint = Some(endpoint.clone());
                is_changed = true;
            }
            if is_new || awaiting.contains(instance) {
                events.push(PushEvent::NewEndpoint {
                    instance: instance.clone(),
                    endpoint: Endpoint::from(&endpoint),
                    hold: Hold::none(),
                });
            }
        }
        if is_changed {
            save(&backend.state);
        }
        events
    };
    // Outside the lock, since the handler may call back into the crate.
    for event in events {
        crate::emit(event);
    }
}

/// APNs couldn't register the app: the instances that asked for their endpoint hear why.
fn on_registration_failed(error: impl Fn() -> Error) {
    let awaiting = match lock(&BACKEND).as_mut() {
        Some(backend) => std::mem::take(&mut backend.awaiting),
        None => return,
    };
    for instance in awaiting {
        crate::emit(PushEvent::RegistrationFailed {
            instance,
            error: error(),
        });
    }
}

/// A push came for the app, with `data` as its payload's JSON. APNs doesn't say which instance
/// it's for.
fn on_push(data: Vec<u8>, hold: Hold) {
    crate::emit(PushEvent::Message(PushMessage::new(None, data, hold)));
}

fn build_provider() -> Provider {
    Provider {
        id: APNS_ID.to_owned(),
        name: "Apple Push Notification service".to_owned(),
        kind: ProviderKind::Apns,
    }
}

/// Whether this process is an app extension, e.g. a notification service extension.
fn is_app_extension() -> bool {
    // The main bundle can't change while the process runs.
    static IS_APP_EXTENSION: OnceLock<bool> = OnceLock::new();
    *IS_APP_EXTENSION.get_or_init(|| {
        autoreleasepool(|_| {
            NSBundle::mainBundle()
                .bundlePath()
                .to_string()
                .ends_with(".appex")
        })
    })
}

/// The state file, in the app's own Application Support folder (on macOS, shared by every
/// unsandboxed app, so in a folder named for the app).
fn get_state_path(app_id: &str) -> Result<PathBuf> {
    let is_folder_name =
        !app_id.is_empty() && app_id != "." && app_id != ".." && !app_id.contains(['/', '\0']);
    if !is_folder_name {
        return Err(Error::Platform(format!(
            "the app id {app_id:?} can't name a folder"
        )));
    }
    let support = NSFileManager::defaultManager()
        .URLsForDirectory_inDomains(
            NSSearchPathDirectory::ApplicationSupportDirectory,
            NSSearchPathDomainMask::UserDomainMask,
        )
        .firstObject()
        .and_then(|url| url.to_file_path())
        .ok_or_else(|| Error::Platform("the app has no Application Support folder".to_owned()))?;
    Ok(support.join(app_id).join("robius-push").join("state.json"))
}

/// Saves `state`, logging a failure: the registration still works until the app exits.
fn save(state: &StateFile<SavedInstance>) {
    prepare_folder(state.path());
    if let Err(error) = state.save() {
        log_error!("couldn't save the push state: {error}");
    }
}

/// Makes the state's folder, once per process. It's kept out of backups, since a backup restored
/// on another device would bring this device's token along, which that device can't use. On iOS,
/// its files can be read from the first unlock on, so a push that starts the app in the
/// background can read them while the device is locked.
fn prepare_folder(state_path: &Path) {
    static PREPARE: Once = Once::new();
    PREPARE.call_once(|| {
        let Some(folder) = state_path.parent() else {
            return;
        };
        // A failure here is the save's to report.
        if std::fs::create_dir_all(folder).is_err() {
            return;
        }
        autoreleasepool(|_| {
            let Some(url) = NSURL::from_directory_path(folder) else {
                return;
            };
            let yes = NSNumber::new_bool(true);
            let yes: &AnyObject = &yes;
            // SAFETY: the key takes an NSNumber holding a bool.
            let excluded = unsafe {
                url.setResourceValue_forKey_error(
                    Some(yes),
                    objc2_foundation::NSURLIsExcludedFromBackupKey,
                )
            };
            if let Err(error) = excluded {
                log_warn!(
                    "couldn't keep the push state out of backups: {}",
                    error.localizedDescription()
                );
            }
            #[cfg(target_os = "ios")]
            {
                // SAFETY: Foundation's constant.
                let class: &AnyObject = unsafe {
                    objc2_foundation::NSURLFileProtectionCompleteUntilFirstUserAuthentication
                };
                // SAFETY: the key takes one of the NSURLFileProtection values.
                let protected = unsafe {
                    url.setResourceValue_forKey_error(
                        Some(class),
                        objc2_foundation::NSURLFileProtectionKey,
                    )
                };
                if let Err(error) = protected {
                    log_warn!(
                        "couldn't set the push state's data protection: {}",
                        error.localizedDescription()
                    );
                }
            }
        });
    });
}
