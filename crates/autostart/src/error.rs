use std::fmt;

/// The result of a call that concerns the automatic start.
pub type Result<T> = std::result::Result<T, Error>;

/// Why a call that concerns the automatic start failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// This platform doesn't start apps at login, or not ones that are packaged like this app.
    Unsupported,
    /// The app's id isn't valid, as [`Autostart::new`](crate::Autostart::new) describes.
    InvalidId,
    /// The argument isn't valid, as [`Autostart::set_argument`](crate::Autostart::set_argument)
    /// describes.
    InvalidArgument,
    /// The user or an administrator's policy doesn't allow the change.
    Denied,
    /// The command that starts the app can't be stored: its path is too long for Windows, which
    /// takes 260 characters along with the argument, or isn't valid Unicode.
    InvalidPath,
    /// An OS call failed, e.g., writing a file.
    Io(std::io::Error),
    /// The OS refused, for the reason it gives.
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
            Self::Unsupported => f.write_str("the app can't start at login here"),
            Self::InvalidId => f.write_str("the app's id isn't valid"),
            Self::InvalidArgument => f.write_str("the automatic start's argument isn't valid"),
            Self::Denied => f.write_str("the user or a policy doesn't allow it"),
            Self::InvalidPath => {
                f.write_str("the path to the app is too long or isn't valid Unicode")
            }
            Self::Io(error) => write!(f, "I/O error: {error}"),
            Self::Platform(reason) => f.write_str(reason),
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
