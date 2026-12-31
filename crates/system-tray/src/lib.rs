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
#[allow(unused_macros)]
macro_rules! log_warn {
    ($($arg:tt)+) => {{
        #[cfg(feature = "log")]
        log::warn!($($arg)+);
        #[cfg(not(feature = "log"))]
        let _ = format_args!($($arg)+);
    }};
}

mod error;
mod icon;
mod menu;
mod sys;

use std::{
    fmt,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::Arc,
};

pub use error::{Error, Result};
pub use icon::Icon;
pub use menu::MenuItem;

/// What the user does with a [`TrayIcon`], or whether it can be seen.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TrayEvent {
    /// The user clicked the icon, or chose it with the keyboard. Most apps open their window then.
    Click {
        /// The token for bringing the app's window forward (Linux). Pass it to your toolkit's
        /// window activation (Makepad: `WindowRef::activate`) right away, since the desktop
        /// accepts it once and only for a short while. `None` elsewhere, and where the desktop
        /// needs none.
        activation_token: Option<String>,
    },
    /// The user chose an entry of the icon's menu.
    MenuItem {
        /// The id that the entry was made with.
        id: String,
        /// The same as for a click.
        activation_token: Option<String>,
    },
    /// Whether the user can see the icon changed, as [`TrayIcon::is_visible`] now says.
    VisibilityChanged(bool),
}

/// What kind of app an icon is for, which some Linux desktops sort their tray by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Category {
    /// Any other app.
    #[default]
    ApplicationStatus,
    /// A chat or mail app.
    Communications,
    /// A service of the system.
    SystemServices,
    /// The state of some hardware, e.g., a battery.
    Hardware,
}

/// An icon in the system tray, until it's dropped.
///
/// Its functions may be called from any thread, including from the icon's own handler, and take
/// effect a moment later.
pub struct TrayIcon(sys::TrayIcon);

impl TrayIcon {
    /// Starts to describe an icon, which [`TrayIconBuilder::show`] then adds to the tray.
    ///
    /// The `id` names the icon to the desktop, e.g., `org.example.App`, so the user's choices for
    /// it stay from one run to the next. Give each of an app's icons its own, always the same one.
    /// The `title` is what people call it, normally the app's name.
    pub fn builder(id: impl Into<String>, title: impl Into<String>, icon: Icon) -> TrayIconBuilder {
        let title = title.into();
        TrayIconBuilder {
            id: id.into(),
            tooltip: title.clone(),
            title,
            icon,
            menu: Vec::new(),
            category: Category::default(),
            is_shown_on_macos: true,
        }
    }

    /// Whether the user can see the icon, or could if the tray weren't collapsed.
    ///
    /// It starts out `false` until the desktop shows the icon, which takes a moment, and stays
    /// `false` on a desktop without a tray, such as GNOME without its AppIndicator extension, and
    /// on a Mac whose user hid the icon. Each change sends a [`TrayEvent::VisibilityChanged`].
    pub fn is_visible(&self) -> bool {
        self.0.is_visible()
    }

    /// Whether the user can get back to your app while it has no window: through this icon while
    /// it's visible, or through the Dock on macOS, unless your app hides its icon there.
    ///
    /// An app should only keep running without a window while this is `true`. It can change along
    /// with a [`TrayEvent::VisibilityChanged`].
    pub fn can_run_without_window(&self) -> bool {
        #[cfg(target_os = "macos")]
        if sys::has_dock_icon() {
            return true;
        }
        self.is_visible()
    }

    /// Replaces the picture.
    pub fn set_icon(&self, icon: Icon) {
        self.0.set_icon(icon);
    }

    /// Replaces the text that shows when the pointer rests on the icon. GNOME shows none.
    pub fn set_tooltip(&self, tooltip: impl Into<String>) {
        self.0.set_tooltip(tooltip.into());
    }

    /// Replaces the menu.
    pub fn set_menu(&self, menu: impl IntoIterator<Item = MenuItem>) {
        self.0.set_menu(menu.into_iter().collect());
    }
}

impl fmt::Debug for TrayIcon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrayIcon")
            .field("is_visible", &self.is_visible())
            .finish()
    }
}

/// Describes a [`TrayIcon`] to add to the tray, which [`TrayIcon::builder`] starts.
#[derive(Clone, Debug)]
pub struct TrayIconBuilder {
    id: String,
    title: String,
    tooltip: String,
    icon: Icon,
    menu: Vec<MenuItem>,
    category: Category,
    is_shown_on_macos: bool,
}

impl TrayIconBuilder {
    /// The text that shows when the pointer rests on the icon, by default its title.
    pub fn tooltip(mut self, tooltip: impl Into<String>) -> Self {
        self.tooltip = tooltip.into();
        self
    }

    /// The menu, by default none. It opens with a right click, and on macOS and GNOME with any
    /// click, so include an entry for what a click does.
    pub fn menu(mut self, menu: impl IntoIterator<Item = MenuItem>) -> Self {
        self.menu = menu.into_iter().collect();
        self
    }

    /// What kind of app the icon is for (Linux).
    pub fn category(mut self, category: Category) -> Self {
        self.category = category;
        self
    }

    /// Whether macOS shows the icon too, in its menu bar, by default `true`. A macOS app goes on
    /// without its windows anyway and comes back from the Dock, so many don't need one.
    pub fn show_on_macos(mut self, is_shown: bool) -> Self {
        self.is_shown_on_macos = is_shown;
        self
    }

    /// Adds the icon to the tray, and calls `handler` for each of its events.
    ///
    /// The handler runs on a thread of this crate's own, or on the main thread on macOS, so pass
    /// events on to your UI's thread, and return soon.
    ///
    /// Returns [`Error::Unsupported`] on platforms without a tray, i.e., Android, iOS, and the web,
    /// and on macOS if it's left out there. On a Linux desktop without a tray, the icon waits for
    /// one instead (see [`TrayIcon::is_visible`]).
    pub fn show(self, handler: impl Fn(TrayEvent) + Send + Sync + 'static) -> Result<TrayIcon> {
        if cfg!(target_os = "macos") && !self.is_shown_on_macos {
            return Err(Error::Unsupported);
        }
        sys::TrayIcon::show(self, Handler(Arc::new(handler))).map(TrayIcon)
    }
}

/// The app's function for an icon's events.
#[derive(Clone)]
struct Handler(Arc<dyn Fn(TrayEvent) + Send + Sync>);

impl Handler {
    /// Calls it. The OS calls some of our code, which nothing may unwind into, so a panic ends here.
    fn call(&self, event: TrayEvent) {
        if catch_unwind(AssertUnwindSafe(|| (self.0)(event))).is_err() {
            log_warn!("the tray icon's handler panicked");
        }
    }
}
