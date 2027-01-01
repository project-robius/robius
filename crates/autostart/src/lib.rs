#![doc = include_str!("../README.md")]
// Without a backend, the code that feeds one goes unused.
#![cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "windows",
        all(target_os = "linux", not(target_env = "ohos")),
    )),
    allow(dead_code)
)]

// Logs failures that no caller hears about, with the `log` feature.
macro_rules! log_warn {
    ($($arg:tt)+) => {{
        #[cfg(feature = "log")]
        log::warn!($($arg)+);
        #[cfg(not(feature = "log"))]
        let _ = format_args!($($arg)+);
    }};
}

mod error;
mod sys;

use std::{env, path::PathBuf, thread};

pub use error::{Error, Result};

const DEFAULT_ARGUMENT: &str = "--autostart";
/// As for the ids of other `robius` crates, e.g., `robius-notifications`.
const MAX_ID_LEN: usize = 128;

/// Whether the app starts when the user logs in to the computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Status {
    /// It starts at the next login.
    Enabled,
    /// It doesn't, because nobody turned that on, or your app or the user turned it off again.
    Disabled,
    /// It doesn't, and only the user can turn it on, in the system's settings, which
    /// [`open_settings`] shows, e.g., since they turned it off there (macOS, and packaged apps on
    /// Windows).
    NeedsApproval,
}

/// The automatic start of an app when the user logs in to the computer.
///
/// It's off until [`set_enabled`](Self::set_enabled) turns it on. The OS remembers that, so your
/// app has nothing to store.
#[derive(Clone, Debug)]
// Each platform needs only some of these.
#[allow(dead_code)]
pub struct Autostart {
    id: String,
    name: String,
    argument: String,
    program: Option<PathBuf>,
    desktop_entry: Option<String>,
    startup_task_id: Option<String>,
}

impl Autostart {
    /// The automatic start of the app with this `id` and `name`.
    ///
    /// The `id` tells its entry from those of other apps, e.g., `org.example.App`, so always use
    /// the same one. It's at most 128 characters, with no whitespace, control characters, or any
    /// of `<>:"/\|?*`, and doesn't end with a dot. The `name` is what people call the app.
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            argument: DEFAULT_ARGUMENT.to_owned(),
            program: None,
            desktop_entry: None,
            startup_task_id: None,
        }
    }

    /// The command-line argument that an automatic start passes to your app, by default
    /// `--autostart`, which your app's own argument parser has to accept.
    ///
    /// It's one word of ASCII letters, digits, and any of `-_=.:/`. macOS passes none to an app
    /// bundle, and neither does Windows to a packaged app, so look at
    /// [`was_started_at_login`](Self::was_started_at_login) instead.
    #[must_use]
    pub fn set_argument(mut self, argument: impl Into<String>) -> Self {
        self.argument = argument.into();
        self
    }

    /// The program to start, if it isn't this process's own executable, e.g., a script that sets up
    /// your app's environment first. macOS always starts an app bundle itself, and Windows a
    /// package.
    ///
    /// By default, it's the executable, or the AppImage that it's in.
    #[must_use]
    pub fn set_program(mut self, program: impl Into<PathBuf>) -> Self {
        self.program = Some(program.into());
        self
    }

    /// Linux: the file name of your app's desktop entry, if it isn't the app's id, e.g., `example`
    /// for `/usr/share/applications/example.desktop`.
    ///
    /// The automatic start then has the same name and icon as your app's launcher. Desktops with a
    /// settings page for automatic starts name their entries like that, too, so your app and that
    /// page change the same one.
    #[must_use]
    pub fn set_desktop_entry(mut self, name: impl Into<String>) -> Self {
        self.desktop_entry = Some(name.into());
        self
    }

    /// Windows: the `TaskId` of the startup task in your app's package manifest, which an app with
    /// an MSIX package needs. Without one, such an app gets [`Error::Unsupported`].
    #[must_use]
    pub fn set_startup_task_id(mut self, task_id: impl Into<String>) -> Self {
        self.startup_task_id = Some(task_id.into());
        self
    }

    /// Prepares the automatic start. Call it once each time your app starts, on the main thread and
    /// before the event loop (Makepad: in `AppMain::init_process`).
    ///
    /// On macOS, this is how [`was_started_at_login`](Self::was_started_at_login) finds out. On
    /// every platform, if the entry starts another copy of your app, e.g., the AppImage of an older
    /// version, it starts this one from now on, which happens in the background.
    pub fn init(&self) {
        sys::watch_launch(self);
        let autostart = self.clone();
        let spawned = thread::Builder::new()
            .name("robius-autostart".to_owned())
            .spawn(move || {
                let refreshed = autostart.validate().and_then(|()| sys::refresh(&autostart));
                if let Err(error) = refreshed {
                    log_warn!("couldn't update the automatic start: {error}");
                }
            });
        if let Err(error) = spawned {
            log_warn!("couldn't update the automatic start: {error}");
        }
    }

    /// Whether the login started this process, so your app can stay in the background, e.g., with
    /// just an icon in the system tray.
    ///
    /// On macOS, it's only known once your app has finished launching (Makepad: from
    /// `Event::Startup` on), and `false` until then.
    pub fn was_started_at_login(&self) -> bool {
        sys::was_started_at_login() || env::args_os().any(|argument| argument == *self.argument)
    }

    /// Whether the app can start at login here, which is always the same, so that it can leave out
    /// its setting for that, e.g., on phones. It's quick, so any thread may call it.
    pub fn is_supported(&self) -> bool {
        sys::is_supported(self)
    }

    /// Whether the app starts when the user logs in, which the user can also change in the system's
    /// settings. It reads files or asks the OS, so call it on a background thread.
    ///
    /// Returns [`Error::Unsupported`] where [`is_supported`](Self::is_supported) is `false`.
    pub fn get_status(&self) -> Result<Status> {
        self.validate()?;
        sys::get_status(self)
    }

    /// Makes the app start when the user logs in, or not anymore, and returns what's true then.
    ///
    /// Only do this when the user asks for it. It doesn't start or quit the app. A Flatpak app's
    /// user may have to allow it first, so call it on a background thread.
    pub fn set_enabled(&self, is_enabled: bool) -> Result<Status> {
        self.validate()?;
        sys::set_enabled(self, is_enabled)?;
        sys::get_status(self)
    }

    fn validate(&self) -> Result<()> {
        let is_file_name = |name: &str| {
            !name.is_empty()
                && name.encode_utf16().count() <= MAX_ID_LEN
                && !name.ends_with('.')
                && !name
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || r#"<>:"/\|?*"#.contains(c))
        };
        if !is_file_name(&self.id) || !self.desktop_entry.as_deref().map_or(true, is_file_name) {
            return Err(Error::InvalidId);
        }
        let is_valid_argument = !self.argument.is_empty()
            && self
                .argument
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_=.:/".contains(c));
        if !is_valid_argument {
            return Err(Error::InvalidArgument);
        }
        Ok(())
    }
}

/// Opens the page of the system's settings where the user chooses which apps start at login
/// (macOS 13+ and Windows). Elsewhere, it returns [`Error::Unsupported`].
pub fn open_settings() -> Result<()> {
    sys::open_settings()
}
