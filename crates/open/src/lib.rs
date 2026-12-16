//! This crate provides easy Rust interfaces to open URIs across multiple platforms.
//!
//! Supports:
//! - macOS (via `NSWorkspace`)
//! - Android (via `android/content/Intent`)
//! - Linux (via `xdg-open`)
//! - Windows (via `Launcher`, or `ShellExecuteW` for local files)
//! - iOS (via `UIApplication`, or `UIDocumentInteractionController` for local files)
//! 
//! URIs take many different forms: URLs (`http://`), `tel:`, `mailto:`, `file://`,
//! and more (see the [official list of schemes](https://www.iana.org/assignments/uri-schemes/uri-schemes.xhtml)).
//! 
//! ## Examples
//! 
//! ```rust
//! use robius_open::Uri;
//! Uri::new("tel:+61 123 456 789")
//!    .open()
//!    .expect("failed to open telephone URI");
//! ```
//! 
//! ```rust
//! use robius_open::Uri;
//! Uri::new("http://www.google.com")
//!    .open_with_completion(|success| {
//!       println!("Opened URI? {success}");
//!    })
//!    .expect("failed to open URL");
//! ```
//!
//! ## Opening local files
//!
//! To open a local file in the default app for its type, open its `file:` URI,
//! with its path percent-encoded (like the URIs that `url::Url::from_file_path()` returns),
//! e.g., `file:///home/me/My%20File.txt`.
//! If the file doesn't exist, opening it returns [Error::NotFound].
//!
//! - On iOS, other apps can't open this app's files, so this shows a preview of the file instead,
//!   from which the user can share it or open it in another app.
//! - On Android, other apps can't open `file:` URIs, so this only works for a file in shared storage,
//!   which this opens through its `content:` URI in the media store instead.
//!   When opening a `content:` URI, this lets the other app read the file if this app can,
//!   e.g., for a file that this app saved to the Downloads collection.

#![allow(clippy::result_unit_err)]

mod error;
mod file_uri;
mod sys;

pub use error::{Error, Result};

/// A uniform resource identifier.
pub struct Uri<'a, 'b> {
    uri: &'a str,
    inner: sys::Uri<'a, 'b>,
}

impl<'a, 'b> Uri<'a, 'b> {
    /// Constructs a new URI.
    pub fn new(s: &'a str) -> Self {
        Self {
            uri: s,
            inner: sys::Uri::new(s),
        }
    }

    /// Sets the action to perform with this URI.
    ///
    /// This only has an effect on Android, and corresponds to an [action
    /// activity][aa]. By default, it is set to `"ACTION_VIEW"`.
    ///
    /// # Examples
    ///
    /// ```
    /// # use robius_open::Uri;
    /// Uri::new("tel:+61 123 456 789")
    ///     .action("ACTION_DIAL")
    ///     .open()
    ///     .expect("failed to open telephone URI");
    /// ```
    ///
    /// [aa]: https://developer.android.com/reference/android/content/Intent#standard-activity-actions
    pub fn action(self, action: &'b str) -> Self {
        Self {
            uri: self.uri,
            inner: self.inner.action(action),
        }
    }

    /// Opens this URI.
    ///
    /// Any thread can call this.
    ///
    /// Note that the returned `Result` does not necessarily indicate whether
    /// the URI was successfully opened by the system.
    /// For that purpose, you should use [`Self::open_with_completion()`].
    pub fn open(self) -> Result<()> {
        self.open_with_completion(|_success| {
            #[cfg(feature = "log")]
            log::debug!("Uri::open(): called on_completion closure, success: {}", _success);
        })
    }

    /// Opens this URI, with a callback for determining if the URI was successfully opened.
    ///
    /// Any thread can call this.
    ///
    /// Note that the returned `Result` does not *necessarily* indicate whether
    /// the URI was successfully opened by the system.
    /// For that purpose, the given `on_completion` callback will be called
    /// with a boolean indicating whether the URI was successfully opened.
    /// If this returns an error, the callback is called with `false` before this returns,
    /// or not at all.
    ///
    /// Thus, the URI was *not* successfully opened if this function returns an error,
    /// **OR** if the `on_completion` callback is invoked with `false`.
    ///
    /// The callback runs on the calling thread before this returns, except:
    /// - On iOS, it runs on the main thread: for a `file:` URI, before this returns,
    ///   and for any other URI, asynchronously, once the system has tried to open it.
    /// - On Linux, it runs on a new thread, once `xdg-open` exits.
    ///
    /// If the URI is for a local file that doesn't exist, this returns [Error::NotFound]
    /// (see [the crate-level docs](crate#opening-local-files)).
    pub fn open_with_completion<F>(self, on_completion: F) -> Result<()>
    where
        F: Fn(bool) + Send + 'static,
    {
        // Passing an empty URI can cause your app to be killed on certain platforms.
        if self.inner.is_empty() {
            #[cfg(feature = "log")]
            log::error!("Error: cannot open an empty URI.");

            return Err(Error::MalformedUri);
        }
        // Report a missing file here, rather than opening an app that can only show an error.
        if let Some(path) = file_uri::local_path(self.uri) {
            if matches!(path.try_exists(), Ok(false)) {
                return Err(Error::NotFound);
            }
        }
        self.inner.open(on_completion)
    }
}
