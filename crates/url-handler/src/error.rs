use std::fmt;

/// The result of a URL handler call.
pub type Result<T> = std::result::Result<T, Error>;

/// Why a URL handler call failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The app id given to `AppUrls::new` is malformed.
    InvalidId,
    /// A scheme isn't a valid URL scheme of at least two characters.
    InvalidScheme,
    /// `register` was already called in this process.
    AlreadyRegistered,
    /// This platform, or this feature on it, isn't supported.
    Unsupported,
    /// An I/O call failed, e.g. reading a desktop entry.
    Io(std::io::Error),
    /// The OS call failed. The message says why.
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
            Self::InvalidId => f.write_str("the app id is invalid"),
            Self::InvalidScheme => f.write_str("a URL scheme is invalid"),
            Self::AlreadyRegistered => f.write_str("the app's URLs were already registered"),
            Self::Unsupported => f.write_str("opening URLs in the app isn't supported here"),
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
