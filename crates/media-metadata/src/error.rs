use std::fmt;

/// The result of reading a media file.
pub type Result<T> = std::result::Result<T, Error>;

/// Why a media file couldn't be read.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// This platform isn't supported, or this device lacks what the crate uses there:
    /// e.g., both GStreamer and FFmpeg on Linux, or Media Foundation on a Windows N edition.
    Unsupported,
    /// Couldn't acquire the Android environment.
    ///
    /// See the `robius-android-env` crate for more details.
    AndroidEnvironment,
    /// The file at the path doesn't exist or can't be accessed.
    Io(std::io::Error),
    /// The platform can't read this file: it's damaged, it isn't a media file,
    /// or it has a format that the platform doesn't know. The message says more.
    Unreadable(String),
    /// The file has no video to get a picture of.
    NoVideo,
}

impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("reading media files isn't supported here"),
            Self::AndroidEnvironment => f.write_str("couldn't access the Android/Java environment"),
            Self::Io(error) => write!(f, "couldn't access the media file: {error}"),
            Self::Unreadable(reason) => write!(f, "couldn't read the media file: {reason}"),
            Self::NoVideo => f.write_str("the media file has no video"),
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
