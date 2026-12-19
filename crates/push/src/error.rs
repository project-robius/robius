use std::fmt;

/// The result of a push call.
pub type Result<T> = std::result::Result<T, Error>;

/// Why a push call, or a registration, failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// `init` hasn't succeeded yet.
    NotInitialized,
    /// `init` already succeeded in this process.
    AlreadyInitialized,
    /// There's no push service to register with, e.g. no UnifiedPush distributor and no Google
    /// Play services on an Android device.
    NoProvider,
    /// No provider has the id that `RegisterOptions::provider` named.
    UnknownProvider,
    /// The provider can't be used anymore, e.g. the distributor was uninstalled.
    ProviderUnavailable,
    /// The user has to open the provider's app first, e.g. to log in to its server.
    ActionRequired,
    /// The provider only takes registrations with a VAPID key, and none was given.
    VapidRequired,
    /// The provider couldn't reach its server.
    Network,
    /// This platform, or push on it, isn't supported.
    Unsupported,
    /// Reading or writing the crate's saved state failed.
    Io(std::io::Error),
    /// The OS call or the provider failed. The message says why.
    Platform(String),
}

impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInitialized => f.write_str("push isn't set up yet"),
            Self::AlreadyInitialized => f.write_str("push was already set up"),
            Self::NoProvider => f.write_str("no push service on this device"),
            Self::UnknownProvider => f.write_str("that push service isn't available"),
            Self::ProviderUnavailable => f.write_str("the push service is no longer available"),
            Self::ActionRequired => f.write_str("the push service's app needs your attention"),
            Self::VapidRequired => f.write_str("the push service requires a VAPID key"),
            Self::Network => f.write_str("couldn't reach the push server"),
            Self::Unsupported => f.write_str("push isn't supported here"),
            Self::Io(error) => write!(f, "I/O error: {error}"),
            Self::Platform(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}
