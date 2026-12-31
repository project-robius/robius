use std::fmt;

/// The result of a system tray call.
pub type Result<T> = std::result::Result<T, Error>;

/// Why a system tray call failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// This platform has no system tray, or the app doesn't want an icon there.
    Unsupported,
    /// The icon's pixels don't match its size, or it has none.
    InvalidIcon,
    /// An OS call failed, e.g., starting a thread.
    Io(std::io::Error),
}

impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("there's no system tray for the app here"),
            Self::InvalidIcon => f.write_str("the icon's pixels don't match its size"),
            Self::Io(error) => write!(f, "I/O error: {error}"),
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
