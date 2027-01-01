use std::{
    fmt,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering::SeqCst},
        mpsc,
    },
};

use crate::{dispatch, lifetime, sys, Error, Result};

/// The flag an uninstaller passes so the app removes what `register_app` stored.
const UNREGISTER_FLAG: &str = "--unregister-notifications";
/// Windows' limit for an AppUserModelID, in UTF-16 units.
pub(crate) const MAX_ID_LEN: usize = 128;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

static IS_REGISTERED: AtomicBool = AtomicBool::new(false);
static LAUNCH: AtomicU8 = AtomicU8::new(Launch::Normal as u8);

/// How the app identifies itself to the OS notification system.
#[derive(Clone, PartialEq, Eq)]
pub struct AppIdentity {
    pub(crate) id: String,
    pub(crate) display_name: String,
    pub(crate) status_icon: Option<&'static [u8]>,
    pub(crate) single_instance: bool,
    pub(crate) background_launch: bool,
    pub(crate) activator_clsid: Option<String>,
}

impl AppIdentity {
    /// `id` names the app where the OS has no package or bundle id (Windows AUMID, Linux desktop
    /// entry); `display_name` is its name as people see it.
    pub fn new(id: impl Into<String>, display_name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            display_name: display_name.into(),
            status_icon: None,
            single_instance: false,
            background_launch: false,
            activator_clsid: None,
        }
    }

    /// A white-on-transparent mark for status bars, as PNG bytes (Android's notification icon).
    ///
    /// Make it 96 x 96 pixels; only its alpha channel is drawn.
    #[must_use]
    pub fn set_status_icon(mut self, png: &'static [u8]) -> Self {
        self.status_icon = Some(png);
        self
    }

    /// A later launch hands off to the running instance, which gets `Activated` with an empty id
    /// (on Linux, with the later launch's activation token), and the later launch gets
    /// `Launch::Exit`. That's on Windows and Linux; the other platforms keep one instance anyway.
    /// The running instance takes hand-offs while it has a UI handler or never had one, until it
    /// ends through the idle handler or calls `on_app_exit`, and makes them wait a moment while
    /// it checks whether it's idle. If it neither takes the hand-off nor exits within 30 s, the
    /// later launch starts normally beside it, and takes its place once it exits. The hand-off
    /// itself is quick, unless the running process is frozen (in a debugger, or while a crash
    /// dump is written), which `register_app` waits out.
    #[must_use]
    pub fn set_single_instance(mut self, single_instance: bool) -> Self {
        self.single_instance = single_instance;
        self
    }

    /// This launch stays in the background, e.g. since the login started it (see
    /// `robius-autostart`). With a single instance, a running one that has a UI handler then hears
    /// nothing of this launch, which gets `Launch::Exit`. One without a UI handler, e.g. one that
    /// only handles a push, finishes first, however long that takes, and then this launch takes its
    /// place. On Linux, a launch with `--background-launch` always is one (see `robius-push`).
    #[must_use]
    pub fn set_background_launch(mut self, background_launch: bool) -> Self {
        self.background_launch = background_launch;
        self
    }

    /// MSIX only: the `ToastActivatorCLSID` from the app's package manifest, without which
    /// `register_app` returns `Error::InvalidAppIdentity` in a packaged app.
    #[must_use]
    pub fn set_activator_clsid(mut self, clsid: impl Into<String>) -> Self {
        self.activator_clsid = Some(clsid.into());
        self
    }

    /// Checks the identity the same way on every platform, so one that works anywhere works everywhere.
    pub(crate) fn validate(&self) -> Result<()> {
        // The id is a folder name on Windows too, which drops a trailing dot and can't have
        // control characters or `<>:"/\|?*`. So each id is its own folder name, and none names a
        // parent. Ids that differ only in case still share a folder, since Windows ignores case.
        let id_is_valid = !self.id.is_empty()
            && !self.id.ends_with('.')
            && self.id.encode_utf16().count() <= MAX_ID_LEN
            && !self.id.chars().any(|c| {
                c.is_whitespace()
                    || c.is_control()
                    || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            });
        let display_name_is_valid =
            !self.display_name.trim().is_empty() && !self.display_name.contains('\0');
        // A GUID, with or without braces.
        let clsid_is_valid = self.activator_clsid.as_deref().map_or(true, |clsid| {
            let clsid = clsid
                .strip_prefix('{')
                .and_then(|clsid| clsid.strip_suffix('}'))
                .unwrap_or(clsid);
            let groups: Vec<&str> = clsid.split('-').collect();
            groups.len() == 5
                && groups.iter().zip([8, 4, 4, 4, 12]).all(|(group, len)| {
                    group.len() == len && group.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
        });
        let status_icon_is_valid = self
            .status_icon
            .map_or(true, |png| png.starts_with(PNG_SIGNATURE));
        if id_is_valid && display_name_is_valid && clsid_is_valid && status_icon_is_valid {
            Ok(())
        } else {
            Err(Error::InvalidAppIdentity)
        }
    }
}

impl fmt::Debug for AppIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppIdentity")
            .field("id", &self.id)
            .field("display_name", &self.display_name)
            .field("status_icon_len", &self.status_icon.map(<[u8]>::len))
            .field("single_instance", &self.single_instance)
            .field("background_launch", &self.background_launch)
            .field("activator_clsid", &self.activator_clsid)
            .finish()
    }
}

/// Why the OS started this process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[must_use = "the app must exit right away on `Launch::Exit`"]
#[non_exhaustive]
pub enum Launch {
    /// A normal launch.
    #[default]
    Normal,
    /// The OS started this process to deliver notification interactions.
    Notification,
    /// Nothing more to do here (another instance took this launch, or this was an uninstaller's
    /// cleanup run); exit now.
    Exit,
}

/// Registers the app with the OS's notifications and says why this process started.
/// Call it once, first, before any window (on Apple platforms, before launch finishes), on the
/// thread that will create the windows.
pub fn register_app(identity: AppIdentity) -> Result<Launch> {
    identity.validate()?;
    if std::env::args_os().any(|arg| arg == UNREGISTER_FLAG) {
        if let Err(error) = unregister(identity) {
            log_error!("couldn't unregister the app's notifications: {error}");
        }
        set_launch(Launch::Exit);
        return Ok(Launch::Exit);
    }
    if IS_REGISTERED.swap(true, SeqCst) {
        return Err(Error::InvalidAppIdentity);
    }
    let launch =
        sys::register_app(&identity).inspect_err(|_| IS_REGISTERED.store(false, SeqCst))?;
    set_launch(launch);
    Ok(launch)
}

/// Why this process started, as far as the crate knows yet; on macOS it can turn from
/// `Normal` to `Notification` once launch finishes.
pub fn get_launch() -> Launch {
    match LAUNCH.load(SeqCst) {
        launch if launch == Launch::Notification as u8 => Launch::Notification,
        launch if launch == Launch::Exit as u8 => Launch::Exit,
        _ => Launch::Normal,
    }
}

/// Removes what `register_app` stored in the OS and this app's notifications (uninstallers).
pub fn unregister_app(identity: &AppIdentity) -> Result<()> {
    identity.validate()?;
    unregister(identity.clone())
}

/// Records why this process started, which only moves forward: `Normal`, `Notification`, `Exit`.
/// Backends may call it before anything fallible, so a failed registration can't hide the launch.
pub(crate) fn set_launch(launch: Launch) {
    if launch == Launch::Exit {
        LAUNCH.store(Launch::Exit as u8, SeqCst);
    } else if LAUNCH
        .compare_exchange(Launch::Normal as u8, launch as u8, SeqCst, SeqCst)
        .is_ok()
        && launch == Launch::Notification
    {
        lifetime::watch_for_idle();
    }
}

/// Runs the backend's removal on the OS thread and waits for it, however long it takes.
fn unregister(identity: AppIdentity) -> Result<()> {
    if !sys::SUPPORTED {
        return Ok(());
    }
    let (done, result) = mpsc::channel();
    dispatch::queue(move || {
        let _ = done.send(sys::unregister_app(&identity));
    })?;
    result.recv().unwrap_or_else(|_| {
        Err(Error::Platform(
            "unregistering the app stopped partway".to_owned(),
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_their_own_folder_names() {
        let is_valid = |id: &str| AppIdentity::new(id, "Example").validate().is_ok();
        assert!(is_valid("org.example.App"));
        assert!(is_valid("my-co.app_x"));
        for id in ["a\u{1}b", "a\u{7f}b", "org.app.", ".."] {
            assert!(!is_valid(id), "{id:?} is valid");
        }
        // The rest of what `get_folder_name` replaces on Windows.
        for c in r#"<>:"/\|?*"#.chars() {
            let id = format!("org.app{c}a");
            assert!(!is_valid(&id), "{id:?} is valid");
        }
    }
}
