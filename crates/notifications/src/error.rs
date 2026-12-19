use std::fmt;

/// The result of a notification call.
pub type Result<T> = std::result::Result<T, Error>;

/// Why a notification call failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The notification has no title, no body and no messages.
    Empty,
    /// A field was malformed, e.g. an empty or duplicate id, a NUL in an id, or a U+001F in a
    /// notification's or message's id. Action ids are compared as Windows reads them, with C0
    /// controls, U+FFFE and U+FFFF as spaces and a CRLF as one.
    InvalidNotification,
    /// The app identity was malformed, or `register_app` came twice or too late.
    InvalidAppIdentity,
    /// The user or system hasn't allowed this app to show notifications.
    PermissionDenied,
    /// The app isn't running from an app bundle (macOS `cargo run`), or an app extension isn't
    /// running from its `.appex` bundle.
    NoAppBundle,
    /// No notification service is running, e.g. no Linux notification daemon.
    NoService,
    /// An interaction handler was already set.
    HandlerAlreadySet,
    /// This platform, or this feature on it, isn't supported.
    Unsupported,
    /// Reading a file the notification needs failed, e.g. its image.
    Io(std::io::Error),
    /// The OS call failed. The message says why.
    Platform(String),
}

impl Error {
    /// Whether the call can't work in this process at all (`Unsupported` or `NoAppBundle`), so
    /// trying again won't help.
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unsupported | Self::NoAppBundle)
    }
}

/// What a call reports when the OS lets go of it without answering.
pub(crate) fn build_never_answered_error() -> Error {
    Error::Platform("the OS never answered".to_owned())
}

impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("the notification has no title, body or messages"),
            Self::InvalidNotification => f.write_str("a notification field is invalid"),
            Self::InvalidAppIdentity => {
                f.write_str("the app identity is invalid, or was registered twice or too late")
            }
            Self::PermissionDenied => f.write_str("the app isn't allowed to show notifications"),
            Self::NoAppBundle => {
                f.write_str("the app isn't running from an app or extension bundle")
            }
            Self::NoService => f.write_str("no notification service is running"),
            Self::HandlerAlreadySet => f.write_str("an interaction handler was already set"),
            Self::Unsupported => f.write_str("notifications aren't supported here"),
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
