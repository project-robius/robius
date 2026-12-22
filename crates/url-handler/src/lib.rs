#![doc = include_str!("../README.md")]
// Without a backend, the code that feeds one goes unused.
#![cfg_attr(
    not(any(
        target_os = "android",
        target_os = "ios",
        target_os = "macos",
        target_os = "windows",
        all(target_os = "linux", not(target_env = "ohos")),
    )),
    allow(dead_code)
)]

// Logs failures that no caller hears about, with the `log` feature.
macro_rules! log_at {
    ($level:ident, $($arg:tt)+) => {{
        #[cfg(feature = "log")]
        log::$level!($($arg)+);
        #[cfg(not(feature = "log"))]
        let _ = format_args!($($arg)+);
    }};
}

#[allow(unused_macros)]
macro_rules! log_error {
    ($($arg:tt)+) => { log_at!(error, $($arg)+) };
}

#[allow(unused_macros)]
macro_rules! log_warn {
    ($($arg:tt)+) => { log_at!(warn, $($arg)+) };
}

#[cfg(any(
    target_os = "windows",
    all(target_os = "linux", not(target_env = "ohos"))
))]
mod args;
mod delivery;
mod error;
mod sys;

use std::{
    fmt,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, MutexGuard, PoisonError,
    },
};

pub use delivery::{set_handler, set_wake_handler};
pub use error::{Error, Result};

/// The URLs an app takes, which [`register`] needs.
#[derive(Clone, Debug)]
pub struct AppUrls {
    pub(crate) id: String,
    /// In lowercase, as schemes ignore case.
    pub(crate) schemes: Vec<String>,
}

impl AppUrls {
    /// The URLs of the app with this `id`.
    ///
    /// The id names the app where a later launch passes its URLs to the running instance (Windows
    /// and Linux), e.g. `org.example.App`. Use the same id as for other `robius` crates, e.g.
    /// `robius-notifications`' `AppIdentity`. It's at most 128 characters, with no whitespace,
    /// control characters or any of `<>:"/\|?*`, and doesn't end with a dot.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            schemes: Vec::new(),
        }
    }

    /// Adds a URL scheme the app is registered for, without its `:`, e.g. `myapp` for
    /// `myapp:open?item=1` or `myapp://open`.
    ///
    /// On Windows and Linux, the OS passes a URL it opens in the app as a command-line argument,
    /// so an argument with one of these schemes is a URL to open. Elsewhere the OS passes URLs to
    /// the running app itself, and this list isn't needed, though it doesn't hurt. Either way, the
    /// app has to be registered for its schemes (see the README's App packaging requirements).
    pub fn add_scheme(mut self, scheme: impl Into<String>) -> Self {
        self.schemes.push(scheme.into().to_ascii_lowercase());
        self
    }

    /// Whether `argument` is a URL with one of this app's schemes, i.e. a command-line argument
    /// that [`register`] takes as a URL to open, which the app's own argument parser can skip.
    pub fn is_url_to_open(&self, argument: &str) -> bool {
        get_scheme(argument).is_some_and(|scheme| {
            self.schemes
                .iter()
                .any(|own| own.eq_ignore_ascii_case(scheme))
        })
    }

    fn validate(&self) -> Result<()> {
        let is_valid_id = !self.id.is_empty()
            && self.id.encode_utf16().count() <= 128
            && !self.id.ends_with('.')
            && !self
                .id
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || r#"<>:"/\|?*"#.contains(c));
        if !is_valid_id {
            return Err(Error::InvalidId);
        }
        if !self.schemes.iter().all(|scheme| is_valid_scheme(scheme)) {
            return Err(Error::InvalidScheme);
        }
        Ok(())
    }
}

/// How the process goes on after [`register`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Launch {
    /// Start as usual.
    Normal,
    /// The running instance took this launch's URLs, so exit right away, before showing anything
    /// (Windows and Linux).
    Exit,
}

/// A URL the OS opened in the app.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OpenedUrl {
    /// The whole URL, scheme included, as the OS gave it.
    pub url: String,
    /// The token for bringing the app's window forward, from the launch that brought this URL
    /// (Linux): the Wayland activation token, else the X11 startup id. Pass it to your toolkit's
    /// window activation (Makepad: `WindowRef::activate`) right away, since the desktop accepts it
    /// once and only for a short while. `None` elsewhere: Windows lets the running instance come
    /// forward without one, and the other platforms bring the app forward themselves.
    pub activation_token: Option<String>,
}

impl OpenedUrl {
    pub(crate) fn new(url: String) -> Self {
        Self {
            url,
            activation_token: None,
        }
    }
}

// A URL can hold secrets, e.g. a login's authorization code, so only its scheme is shown.
impl fmt::Debug for OpenedUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scheme = get_scheme(&self.url).unwrap_or("?");
        f.debug_struct("OpenedUrl")
            .field("url", &format_args!("{scheme}:<redacted>"))
            .field("has_activation_token", &self.activation_token.is_some())
            .finish()
    }
}

static IS_REGISTERED: AtomicBool = AtomicBool::new(false);

/// Starts taking the URLs the OS opens in the app, and returns whether to go on.
///
/// Call it once per process, as early as possible and before any window, on the thread that will
/// make the windows (Makepad: in `AppMain::init_process`): on Apple platforms before launch
/// finishes, or the URL that launched the app is lost, and on Windows and Linux before any other
/// crate's single-instance check (e.g. `robius-notifications`' `register_app`), since that
/// one would take the launch without its URLs.
///
/// On Windows and Linux, a launch with URLs among its arguments passes them to the instance that
/// already runs, and gets [`Launch::Exit`] once that one took them. Exit then, before showing
/// anything. Other launches go on, and the first one takes later launches' URLs.
///
/// URLs that arrive before [`set_handler`] wait for it.
pub fn register(urls: AppUrls) -> Result<Launch> {
    urls.validate()?;
    if IS_REGISTERED.swap(true, Ordering::SeqCst) {
        return Err(Error::AlreadyRegistered);
    }
    let result = sys::register(&urls);
    if result.is_err() {
        IS_REGISTERED.store(false, Ordering::SeqCst);
    }
    result
}

/// Whether the OS opens URLs with this scheme (without its `:`) in this app.
///
/// Use it to pick a redirect URL that comes back to this very app, e.g. for a login in the
/// browser. It's `true` where the OS sends this scheme to:
/// - **macOS**: this app bundle. A process that isn't running from one, like a `cargo run` build,
///   never gets URLs, so it's always `false` there.
/// - **iOS**: this app, whose Info.plist lists the scheme.
/// - **Android**: this app, or a chooser that offers it.
/// - **Windows**: this executable, through the scheme's registered command.
/// - **Linux**: this executable (or AppImage, Snap or Flatpak), through the default desktop entry
///   for the scheme, as `xdg-mime` finds it.
///
/// It's `false` where the scheme goes to another app, another copy of this one, or nowhere. It
/// may block for a moment (Linux runs `xdg-mime`), so don't call it on a UI thread.
pub fn opens_this_app(scheme: &str) -> Result<bool> {
    if !is_valid_scheme(scheme) {
        return Err(Error::InvalidScheme);
    }
    sys::opens_this_app(&scheme.to_ascii_lowercase())
}

/// Stops taking later launches' URLs, which then go to the next instance instead (Windows and
/// Linux). Call it as the app exits, so a URL that arrives during the shutdown isn't lost, and
/// call nothing else of this crate afterwards. Elsewhere it does nothing.
pub fn on_app_exit() {
    sys::on_app_exit();
}

/// The scheme of `url`, if it starts with one, as RFC 3986 defines it.
fn get_scheme(url: &str) -> Option<&str> {
    let (scheme, _) = url.split_once(':')?;
    is_valid_scheme(scheme).then_some(scheme)
}

/// Whether `scheme` is a valid URL scheme, a letter and then letters, digits, `+`, `-` or `.`.
/// Single letters aren't, since on Windows they're drive letters (`C:\...`).
fn is_valid_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && scheme.len() > 1
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

#[allow(dead_code)]
pub(crate) fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `job` and returns its result, or `None` if it panicked. A panic from dropping that
/// panic's payload is caught too, and its own payload is leaked, so this can't recurse.
#[allow(dead_code)]
pub(crate) fn catch_panic<R>(job: impl FnOnce() -> R) -> Option<R> {
    match catch_unwind(AssertUnwindSafe(job)) {
        Ok(value) => Some(value),
        Err(payload) => {
            if let Err(nested) = catch_unwind(AssertUnwindSafe(move || drop(payload))) {
                std::mem::forget(nested);
            }
            None
        }
    }
}

/// A 64-bit FNV-1a hash, which stays the same across Rust versions, unlike `DefaultHasher`, so
/// every version of an app finds the same names.
#[allow(dead_code)]
pub(crate) fn hash_fnv1a(bytes: impl IntoIterator<Item = u8>) -> u64 {
    bytes.into_iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}
