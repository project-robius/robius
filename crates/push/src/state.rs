//! The state a backend keeps for its instances, saved as one JSON file that's rewritten whole on
//! every change. It holds private keys, so on Unix only the user can read it.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::{ApnsEnvironment, Endpoint, Error, Provider, ProviderKind, Registration, Result};

/// The format of the file. One written in another format is ignored.
const VERSION: u32 = 1;

/// The file's contents, with `M` as the map of instances (or a reference to one, for saving).
#[derive(Serialize, Deserialize)]
struct Contents<M> {
    version: u32,
    instances: M,
}

/// Every instance's state `T`, as kept in one JSON file.
#[derive(Debug)]
pub(crate) struct StateFile<T> {
    path: PathBuf,
    /// Each instance's state, by instance.
    pub(crate) instances: BTreeMap<String, T>,
}

impl<T: Serialize + DeserializeOwned> StateFile<T> {
    /// No state, to be saved at `path`, e.g. after `load` failed.
    #[cfg_attr(not(any(target_os = "ios", target_os = "macos")), allow(dead_code))]
    pub(crate) fn empty(path: PathBuf) -> Self {
        Self {
            path,
            instances: BTreeMap::new(),
        }
    }

    /// Reads the state saved at `path`. With no file there, or one that can't be parsed (which is
    /// logged), the state is empty, and the next `save` replaces the file.
    pub(crate) fn load(path: PathBuf) -> Result<Self> {
        let instances = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Contents<BTreeMap<String, T>>>(&bytes) {
                Ok(contents) if contents.version == VERSION => contents.instances,
                Ok(contents) => {
                    log_warn!(
                        "ignoring push state in format {} at {}",
                        contents.version,
                        path.display()
                    );
                    BTreeMap::new()
                }
                Err(error) => {
                    log_warn!(
                        "ignoring unreadable push state at {}: {error}",
                        path.display()
                    );
                    BTreeMap::new()
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self { path, instances })
    }

    #[cfg_attr(not(any(target_os = "ios", target_os = "macos")), allow(dead_code))]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Writes every instance's state to the file, creating its folder if needed. It's written to a
    /// temporary file first, then renamed over the old one, so a crash leaves either the old state
    /// or the new one.
    pub(crate) fn save(&self) -> Result<()> {
        let contents = Contents {
            version: VERSION,
            instances: &self.instances,
        };
        let json = serde_json::to_vec_pretty(&contents).map_err(io::Error::from)?;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Named per process, so two processes saving at once don't write into the same file.
        let mut temp_name = self.path.file_name().unwrap_or_default().to_owned();
        temp_name.push(format!(".{}.tmp", std::process::id()));
        let temp_path = self.path.with_file_name(temp_name);
        let written =
            write_private_file(&temp_path, &json).and_then(|()| fs::rename(&temp_path, &self.path));
        if written.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        written.map_err(Error::from)
    }
}

/// Writes `bytes` to a new file at `path` that only this user can read, on Unix, and makes sure
/// they reach the disk.
fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// A [`Provider`], as the state file keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedProvider {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) kind: SavedProviderKind,
}

/// A [`ProviderKind`], as the state file keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SavedProviderKind {
    UnifiedPush,
    Fcm,
    Apns,
    Wns,
}

/// An [`Endpoint`], as the state file keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum SavedEndpoint {
    WebPush {
        url: String,
        public_key: String,
        auth: String,
    },
    Apns {
        token: String,
        environment: SavedApnsEnvironment,
        topic: String,
    },
    Wns {
        channel_uri: String,
    },
}

/// An [`ApnsEnvironment`], as the state file keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SavedApnsEnvironment {
    Development,
    Production,
}

impl From<&Provider> for SavedProvider {
    fn from(provider: &Provider) -> Self {
        Self {
            id: provider.id.clone(),
            name: provider.name.clone(),
            kind: match provider.kind {
                ProviderKind::UnifiedPush => SavedProviderKind::UnifiedPush,
                ProviderKind::Fcm => SavedProviderKind::Fcm,
                ProviderKind::Apns => SavedProviderKind::Apns,
                ProviderKind::Wns => SavedProviderKind::Wns,
            },
        }
    }
}

impl From<&SavedProvider> for Provider {
    fn from(saved: &SavedProvider) -> Self {
        Self {
            id: saved.id.clone(),
            name: saved.name.clone(),
            kind: match saved.kind {
                SavedProviderKind::UnifiedPush => ProviderKind::UnifiedPush,
                SavedProviderKind::Fcm => ProviderKind::Fcm,
                SavedProviderKind::Apns => ProviderKind::Apns,
                SavedProviderKind::Wns => ProviderKind::Wns,
            },
        }
    }
}

impl From<&Endpoint> for SavedEndpoint {
    fn from(endpoint: &Endpoint) -> Self {
        match endpoint {
            Endpoint::WebPush {
                url,
                public_key,
                auth,
            } => Self::WebPush {
                url: url.clone(),
                public_key: public_key.clone(),
                auth: auth.clone(),
            },
            Endpoint::Apns {
                token,
                environment,
                topic,
            } => Self::Apns {
                token: token.clone(),
                environment: match environment {
                    ApnsEnvironment::Development => SavedApnsEnvironment::Development,
                    ApnsEnvironment::Production => SavedApnsEnvironment::Production,
                },
                topic: topic.clone(),
            },
            Endpoint::Wns { channel_uri } => Self::Wns {
                channel_uri: channel_uri.clone(),
            },
        }
    }
}

impl From<&SavedEndpoint> for Endpoint {
    fn from(saved: &SavedEndpoint) -> Self {
        match saved {
            SavedEndpoint::WebPush {
                url,
                public_key,
                auth,
            } => Self::WebPush {
                url: url.clone(),
                public_key: public_key.clone(),
                auth: auth.clone(),
            },
            SavedEndpoint::Apns {
                token,
                environment,
                topic,
            } => Self::Apns {
                token: token.clone(),
                environment: match environment {
                    SavedApnsEnvironment::Development => ApnsEnvironment::Development,
                    SavedApnsEnvironment::Production => ApnsEnvironment::Production,
                },
                topic: topic.clone(),
            },
            SavedEndpoint::Wns { channel_uri } => Self::Wns {
                channel_uri: channel_uri.clone(),
            },
        }
    }
}

/// The [`Registration`] for a saved provider and endpoint, for `get_registration`.
#[cfg_attr(
    not(any(target_os = "android", target_os = "ios", target_os = "macos")),
    allow(dead_code)
)]
pub(crate) fn build_registration(
    provider: &SavedProvider,
    endpoint: Option<&SavedEndpoint>,
) -> Registration {
    Registration {
        provider: provider.into(),
        endpoint: endpoint.map(Endpoint::from),
    }
}
