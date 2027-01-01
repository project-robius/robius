//! Who the app is to Windows: its AppUserModelID (AUMID), its toast activator's CLSID and the
//! registry entries that tie both to the executable, plus how Windows started this process.

use std::{
    ffi::{c_void, OsStr, OsString},
    fmt::Display,
    mem::{size_of, size_of_val},
    os::windows::ffi::OsStrExt,
    path::PathBuf,
    sync::{mpsc, OnceLock},
};

use uuid::Uuid;
use windows::{
    core::{w, GUID, HSTRING, PCWSTR, PWSTR},
    Win32::{
        Foundation::{
            CloseHandle, APPMODEL_ERROR_NO_PACKAGE, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE,
        },
        Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY},
        Storage::Packaging::Appx::{GetCurrentApplicationUserModelId, GetCurrentPackageFullName},
        System::{
            Com::CoTaskMemFree,
            Registry::{
                RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegGetValueW,
                RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_EXPAND_SZ,
                REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RRF_RT_REG_SZ,
            },
            Threading::{GetCurrentProcess, GetCurrentThreadId, OpenProcessToken},
        },
        UI::Shell::{
            FOLDERID_LocalAppData, SHGetKnownFolderPath, SetCurrentProcessExplicitAppUserModelID,
            KF_FLAG_DONT_VERIFY, KF_FLAG_RETURN_FILTER_REDIRECTION_TARGET,
        },
    },
    UI::Notifications::{ToastNotificationManager, ToastNotifier},
};

use super::{activator, delete_file, icon, ignore_not_found, images, keep_first_error};
use crate::{
    dispatch, hash_fnv1a,
    identity::{set_launch, AppIdentity, Launch, MAX_ID_LEN},
    Error, Result,
};

/// Each AUMID's activator CLSID derives from this, so none has to be stored.
const ACTIVATOR_NAMESPACE: Uuid = Uuid::from_u128(0x1371_8fed_012d_4d31_aa80_56a1_35b2_a27a);
/// Our argument on the activator's command line; COM adds `-Embedding` after it.
const TOAST_ACTIVATED_ARG: &str = "-ToastActivated";
/// Holds one folder per AUMID, under `%LOCALAPPDATA%`.
const CRATE_FOLDER: &str = "robius-notifications";
const ICON_FILE: &str = "icon.png";
const TEMPORARY_ICON_FILE: &str = "icon.png.tmp";

static IDENTITY: OnceLock<Identity> = OnceLock::new();

/// The identity the backend works with: the app's own, or one derived from the executable.
pub(super) struct Identity {
    pub(super) aumid: HSTRING,
    pub(super) display_name: String,
    /// The toast activator's class, which only a packaged app that never registered lacks.
    pub(super) clsid: Option<Uuid>,
    /// Runs from an MSIX package, whose manifest names the app and its activator.
    pub(super) packaged: bool,
    pub(super) single_instance: bool,
    pub(super) background_launch: bool,
    /// The thread that called `register_app`, which creates the app's windows.
    pub(super) ui_thread: Option<u32>,
    /// Derived from the executable, since the app never called `register_app`.
    pub(super) is_derived: bool,
}

/// On the caller: sets the identity, then holds the election for which process takes clicks.
pub(super) fn register_app(app: &AppIdentity) -> Result<Launch> {
    // COM starts this process for a click with our own argument and the `-Embedding` it adds,
    // which makepad reads too.
    let is_com_launch = std::env::args_os().skip(1).any(|arg| {
        [TOAST_ACTIVATED_ARG, "-Embedding", "/Embedding"]
            .iter()
            .any(|flag| arg.eq_ignore_ascii_case(flag))
    });
    let launch = if is_com_launch {
        // Recorded before anything can fail, since makepad keeps this launch windowless either way.
        set_launch(Launch::Notification);
        Launch::Notification
    } else {
        Launch::Normal
    };
    if is_elevated() {
        log_warn!("Windows has no notifications for elevated (administrator) processes");
        return Ok(launch);
    }

    let packaged = is_packaged();
    let clsid = if packaged {
        // A package's manifest names its activator, so only the app can say which one.
        app.activator_clsid
            .as_deref()
            .and_then(|clsid| Uuid::parse_str(clsid).ok())
            .ok_or(Error::InvalidAppIdentity)?
    } else {
        derive_activator_clsid(&app.id)
    };
    let identity = Identity {
        aumid: get_aumid(packaged, &app.id),
        display_name: app.display_name.clone(),
        clsid: Some(clsid),
        packaged,
        single_instance: app.single_instance,
        background_launch: app.background_launch,
        ui_thread: Some(unsafe { GetCurrentThreadId() }),
        is_derived: false,
    };
    // The OS thread starts first, so if it can't, no identity is set and the app can try again.
    dispatch::start()?;
    // Fails once the crate used an identity derived from the executable.
    IDENTITY
        .set(identity)
        .map_err(|_| Error::InvalidAppIdentity)?;
    let identity = IDENTITY.get().ok_or(Error::InvalidAppIdentity)?;

    if !packaged {
        // Windows wants this before the app shows any UI, so its windows and toasts are one app.
        if let Err(error) = unsafe { SetCurrentProcessExplicitAppUserModelID(&identity.aumid) } {
            log_warn!("couldn't set the process's AppUserModelID: {error}");
        }
    }
    let (reply, election) = mpsc::channel();
    dispatch::queue(move || activator::elect(identity, clsid, launch, reply))?;
    Ok(election.recv().unwrap_or_else(|_| {
        log_error!("the notification election stopped partway");
        launch
    }))
}

/// The identity `register_app` set, or for an app that never called it, one derived from the
/// executable, which needs no process AUMID since the app's UI may already exist.
pub(super) fn get_or_derive_identity() -> &'static Identity {
    IDENTITY.get_or_init(|| {
        let exe = std::env::current_exe().unwrap_or_default();
        let stem = exe
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        if is_packaged() {
            return Identity {
                aumid: get_aumid(true, &stem),
                display_name: stem,
                clsid: None,
                packaged: true,
                single_instance: false,
                background_launch: false,
                ui_thread: None,
                is_derived: true,
            };
        }
        // The path's hash keeps two copies of an app apart; Windows paths ignore case.
        let hash = hash_fnv1a(exe.to_string_lossy().to_lowercase().bytes());
        let prefix = "Robius.";
        let suffix = format!(".{hash:016x}");
        let mut name: String = stem
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(MAX_ID_LEN - prefix.len() - suffix.len())
            .collect();
        if name.is_empty() {
            name.push_str("App");
        }
        let aumid = format!("{prefix}{name}{suffix}");
        Identity {
            clsid: Some(derive_activator_clsid(&aumid)),
            aumid: HSTRING::from(aumid),
            display_name: if stem.is_empty() { name } else { stem },
            packaged: false,
            single_instance: false,
            background_launch: false,
            ui_thread: None,
            is_derived: true,
        }
    })
}

/// Whether this process is elevated, where Windows has no app notifications.
pub(super) fn is_elevated() -> bool {
    static IS_ELEVATED: OnceLock<bool> = OnceLock::new();
    *IS_ELEVATED.get_or_init(|| {
        let mut token = HANDLE::default();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut len = 0;
        let queried = unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elevation as *mut TOKEN_ELEVATION as *mut c_void),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut len,
            )
        };
        let _ = unsafe { CloseHandle(token) };
        queried.is_ok() && elevation.TokenIsElevated != 0
    })
}

/// The `{CLSID}` form the registry and kernel object names use.
pub(super) fn format_braced_clsid(clsid: &Uuid) -> String {
    format!("{{{}}}", clsid.hyphenated()).to_uppercase()
}

pub(super) fn to_guid(clsid: &Uuid) -> GUID {
    GUID::from_u128(clsid.as_u128())
}

/// On the OS thread: saves the icon and writes the registry entries that make Windows show this
/// app's toasts and bring it their clicks. Packaged apps have all of it in their manifest.
pub(super) fn write_registration(identity: &Identity) -> Result<()> {
    let Some(clsid) = identity.clsid.filter(|_| !identity.packaged) else {
        return Ok(());
    };
    let exe = std::env::current_exe()?;
    let clsid = format_braced_clsid(&clsid);
    // Only an app that called `register_app` can handle a launch for clicks, so a derived
    // identity gets no server and its clicks only come while it runs.
    if !identity.is_derived {
        // The server goes first, so the AUMID's entry never names a server that isn't there.
        let server = Key::create(&format!(r"Software\Classes\CLSID\{clsid}\LocalServer32"))?;
        let mut command = OsString::from("\"");
        command.push(&exe);
        command.push(format!("\" {TOAST_ACTIVATED_ARG}"));
        server.set(PCWSTR::null(), REG_SZ, &command)?;
        server.set(w!("ServerExecutable"), REG_SZ, exe.as_os_str())?;
    }

    // Saves the executable's icon and gets the `IconUri` that names it, while an icon is there.
    let icon_uri = get_app_folder(identity.packaged, &identity.aumid).and_then(|folder| {
        let temporary = folder.join(TEMPORARY_ICON_FILE);
        // Renamed into place, so Windows never reads a half-written icon.
        let saved = std::fs::create_dir_all(&folder)
            .map_err(Error::from)
            .and_then(|()| icon::save_exe_icon(&exe, &temporary))
            .and_then(|has_icon| {
                if has_icon {
                    std::fs::rename(&temporary, folder.join(ICON_FILE))?;
                }
                Ok(has_icon)
            });
        let uri = format!(
            r"%LOCALAPPDATA%\{CRATE_FOLDER}\{}\{ICON_FILE}",
            get_folder_name(&identity.aumid)
        );
        match saved {
            Ok(has_icon) => has_icon.then_some(uri),
            Err(error) => {
                let _ = std::fs::remove_file(&temporary);
                log_warn!("couldn't save the app's icon for its notifications: {error}");
                // An earlier run's icon is still there to use.
                folder.join(ICON_FILE).is_file().then_some(uri)
            }
        }
    });
    let app = Key::create(&get_aumid_key(&identity.aumid))?;
    app.set(
        w!("DisplayName"),
        REG_EXPAND_SZ,
        OsStr::new(&identity.display_name),
    )?;
    match icon_uri {
        Some(icon_uri) => app.set(w!("IconUri"), REG_EXPAND_SZ, OsStr::new(&icon_uri))?,
        // The shell draws a default icon without one.
        None => {
            let _ = unsafe { RegDeleteValueW(app.0, w!("IconUri")) };
        }
    }
    app.set(w!("CustomActivator"), REG_SZ, OsStr::new(&clsid))
}

/// Whether the registry names our class as the AUMID's activator.
pub(super) fn is_activator_in_registry(identity: &Identity) -> bool {
    let Some(clsid) = identity.clsid else {
        return false;
    };
    // A braced CLSID is 38 characters, plus the NUL.
    let mut value = [0u16; 39];
    let mut size = size_of_val(&value) as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(get_aumid_key(&identity.aumid)),
            w!("CustomActivator"),
            RRF_RT_REG_SZ,
            None,
            Some(value.as_mut_ptr() as *mut c_void),
            Some(&mut size),
        )
    };
    // The size is in bytes and counts the trailing NUL.
    let len = (size as usize / 2).saturating_sub(1);
    read.is_ok()
        && value.get(..len).is_some_and(|value| {
            String::from_utf16_lossy(value).eq_ignore_ascii_case(&format_braced_clsid(&clsid))
        })
}

/// On the OS thread: removes this app's toasts, registry entries, icon and picture copies, and
/// leaves Windows' own settings for the app alone.
pub(super) fn unregister_app(app: &AppIdentity) -> Result<()> {
    let packaged = is_packaged();
    let aumid = get_aumid(packaged, &app.id);
    let scheduled = create_notifier(packaged, &aumid)
        .and_then(|notifier| {
            let toasts = notifier.GetScheduledToastNotifications()?;
            Ok((notifier, toasts))
        })
        .map_err(Error::from)
        .and_then(|(notifier, toasts)| {
            keep_first_error(
                toasts
                    .into_iter()
                    .map(|toast| ignore_not_found(notifier.RemoveFromSchedule(&toast))),
            )
        });
    let history = ToastNotificationManager::History()
        .and_then(|history| {
            if packaged {
                history.Clear()
            } else {
                history.ClearWithId(&aumid)
            }
        })
        .map_err(Error::from);
    let files = get_app_folder(packaged, &aumid).map_or(Ok(()), |folder| {
        let copies = folder.join(images::FOLDER);
        // Only the files the crate wrote, so no id can make this delete anything else.
        let removed = keep_first_error([
            images::remove_copies(&copies, &[], &[]),
            delete_file(&folder.join(ICON_FILE)),
            delete_file(&folder.join(TEMPORARY_ICON_FILE)),
        ]);
        // The app's folders go too, and the shared one once no app has files in it.
        let _ = std::fs::remove_dir(&copies);
        let _ = std::fs::remove_dir(&folder);
        if let Some(root) = folder.parent() {
            let _ = std::fs::remove_dir(root);
        }
        removed
    });
    if packaged {
        return keep_first_error([scheduled, history, files]);
    }
    let clsid = format_braced_clsid(&derive_activator_clsid(&app.id));
    keep_first_error([
        scheduled,
        history,
        delete_key(&get_aumid_key(&app.id)),
        delete_key(&format!(r"Software\Classes\CLSID\{clsid}")),
        files,
    ])
}

/// The toast notifier for `aumid`, or a package's own.
pub(super) fn create_notifier(
    packaged: bool,
    aumid: &HSTRING,
) -> windows::core::Result<ToastNotifier> {
    if packaged {
        ToastNotificationManager::CreateToastNotifier()
    } else {
        ToastNotificationManager::CreateToastNotifierWithId(aumid)
    }
}

fn derive_activator_clsid(aumid: &str) -> Uuid {
    Uuid::new_v5(&ACTIVATOR_NAMESPACE, aumid.as_bytes())
}

/// Whether this process runs from an MSIX package.
fn is_packaged() -> bool {
    let mut len = 0;
    let error = unsafe { GetCurrentPackageFullName(&mut len, PWSTR::null()) };
    error != APPMODEL_ERROR_NO_PACKAGE
}

/// The AUMID a package's manifest gives this process, or else `id`.
fn get_aumid(packaged: bool, id: &str) -> HSTRING {
    if packaged {
        let mut len = 0;
        let _ = unsafe { GetCurrentApplicationUserModelId(&mut len, PWSTR::null()) };
        let mut buffer = vec![0; len as usize];
        let read =
            unsafe { GetCurrentApplicationUserModelId(&mut len, PWSTR(buffer.as_mut_ptr())) };
        // The length counts the trailing NUL.
        buffer.truncate(len.saturating_sub(1) as usize);
        if let Ok(aumid) = read.ok().and_then(|()| HSTRING::from_wide(&buffer)) {
            return aumid;
        }
    }
    HSTRING::from(id)
}

/// The AUMID's own key, under `HKEY_CURRENT_USER`.
fn get_aumid_key(aumid: impl Display) -> String {
    format!(r"Software\Classes\AppUserModelId\{aumid}")
}

/// The app's own folder in the crate's, where Windows can read what the app's toasts show.
pub(super) fn get_app_folder(packaged: bool, aumid: &HSTRING) -> Option<PathBuf> {
    let local_app_data = if packaged {
        // A package's writes to `%LOCALAPPDATA%` land in a place of its own, which is where the
        // shell has to look. It may not be there yet, so the copies make it.
        let path = unsafe {
            SHGetKnownFolderPath(
                &FOLDERID_LocalAppData,
                KF_FLAG_RETURN_FILTER_REDIRECTION_TARGET | KF_FLAG_DONT_VERIFY,
                None,
            )
        }
        .ok()?;
        let folder = unsafe { path.to_hstring() };
        unsafe { CoTaskMemFree(Some(path.0 as *const c_void)) };
        PathBuf::from(folder.ok()?.to_os_string())
    } else {
        PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
    };
    Some(
        local_app_data
            .join(CRATE_FOLDER)
            .join(get_folder_name(aumid)),
    )
}

/// The AUMID as a folder name, with the characters Windows doesn't allow in one replaced. Only
/// an AUMID from a package's manifest could have any, since the app's own id can't.
fn get_folder_name(aumid: &HSTRING) -> String {
    aumid
        .to_string_lossy()
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect()
}

fn delete_key(path: &str) -> Result<()> {
    match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(path)) } {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
        error => Err(windows::core::Error::from(error).into()),
    }
}

/// A registry key under `HKEY_CURRENT_USER`, open for writing until it drops.
struct Key(HKEY);

impl Key {
    fn create(path: &str) -> Result<Self> {
        let mut key = HKEY::default();
        unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                &HSTRING::from(path),
                0,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut key,
                None,
            )
        }
        .ok()?;
        Ok(Self(key))
    }

    /// Sets a string value, the key's default one for a null `name`.
    fn set(&self, name: PCWSTR, kind: REG_VALUE_TYPE, value: &OsStr) -> Result<()> {
        let data: Vec<u8> = value
            .encode_wide()
            .chain(Some(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        unsafe { RegSetValueExW(self.0, name, 0, kind, Some(&data)) }.ok()?;
        Ok(())
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        let _ = unsafe { RegCloseKey(self.0) };
    }
}
