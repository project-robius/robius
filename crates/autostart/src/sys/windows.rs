//! Windows: a command in the user's `Run` key, which Explorer runs at login. An app in an MSIX
//! package has a registry of its own, which Explorer never sees, so it uses a startup task.

use std::{env, io, mem::size_of, sync::OnceLock};

use windows::{
    core::{w, HSTRING, PCWSTR, PWSTR},
    ApplicationModel::{Activation::ActivationKind, AppInstance, StartupTask, StartupTaskState},
    Win32::{
        Foundation::{APPMODEL_ERROR_NO_PACKAGE, ERROR_FILE_NOT_FOUND, HWND, WIN32_ERROR},
        Storage::Packaging::Appx::GetCurrentPackageFullName,
        System::Registry::{
            RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ,
            RRF_RT_ANY,
        },
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    },
};

use crate::{Autostart, Error, Result, Status};

const RUN: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
/// Where Task Manager and the Settings app keep what the user turned off, by the same names.
const APPROVED: PCWSTR =
    w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run");
/// Windows' limit for a command in the `Run` key.
const MAX_COMMAND_LEN: usize = 260;

pub(crate) fn watch_launch(_: &Autostart) {
    // Early, since the app's toolkit may look at these, too.
    was_started_at_login();
}

/// Whether Windows started this package's startup task. Others get the argument instead.
pub(crate) fn was_started_at_login() -> bool {
    static IS_STARTUP_TASK: OnceLock<bool> = OnceLock::new();
    *IS_STARTUP_TASK.get_or_init(|| {
        is_packaged()
            && AppInstance::GetActivatedEventArgs()
                .and_then(|activation| activation.Kind())
                .is_ok_and(|kind| kind == ActivationKind::StartupTask)
    })
}

pub(crate) fn is_supported(autostart: &Autostart) -> bool {
    !is_packaged() || autostart.startup_task_id.is_some()
}

pub(crate) fn get_status(autostart: &Autostart) -> Result<Status> {
    if is_packaged() {
        return Ok(match find_startup_task(autostart)?.State()? {
            StartupTaskState::Enabled | StartupTaskState::EnabledByPolicy => Status::Enabled,
            StartupTaskState::DisabledByUser => Status::NeedsApproval,
            _ => Status::Disabled,
        });
    }
    let name = HSTRING::from(&autostart.id);
    // The first byte is odd for what the user turned off, and what nobody touched has no value.
    let is_turned_off = read_value(APPROVED, &name)?
        .and_then(|value| value.first().copied())
        .is_some_and(|first| first & 1 == 1);
    Ok(if read_value(RUN, &name)?.is_some() && !is_turned_off {
        Status::Enabled
    } else {
        Status::Disabled
    })
}

pub(crate) fn set_enabled(autostart: &Autostart, is_enabled: bool) -> Result<()> {
    if is_packaged() {
        let task = find_startup_task(autostart)?;
        if is_enabled {
            task.RequestEnableAsync()?.get()?;
        } else {
            task.Disable()?;
        }
        return match task.State()? {
            StartupTaskState::DisabledByPolicy if is_enabled => Err(Error::Denied),
            StartupTaskState::EnabledByPolicy if !is_enabled => Err(Error::Denied),
            _ => Ok(()),
        };
    }
    let name = HSTRING::from(&autostart.id);
    if is_enabled {
        write_command(&name, &get_command(autostart)?)?;
    } else {
        delete_value(RUN, &name)?;
    }
    delete_value(APPROVED, &name)
}

pub(crate) fn refresh(autostart: &Autostart) -> Result<()> {
    if is_packaged() {
        return Ok(());
    }
    let name = HSTRING::from(&autostart.id);
    let Some(value) = read_value(RUN, &name)? else {
        return Ok(());
    };
    let units: Vec<u16> = value
        .chunks_exact(2)
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
        .take_while(|unit| *unit != 0)
        .collect();
    let current = String::from_utf16_lossy(&units);
    let command = get_command(autostart)?;
    // One without our argument isn't ours, so it stays as the user wrote it.
    let is_ours = current.split_whitespace().last() == Some(&autostart.argument);
    if is_ours && current != command {
        write_command(&name, &command)?;
    }
    Ok(())
}

pub(crate) fn open_settings() -> Result<()> {
    let page = w!("ms-settings:startupapps");
    // SAFETY: every string is either static or null, which the function takes for what we leave out.
    let result = unsafe {
        ShellExecuteW(
            HWND::default(),
            PCWSTR::null(),
            page,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // It's above 32 on success. Windows before 10 doesn't know such pages.
    if result.0 > 32 {
        Ok(())
    } else {
        Err(Error::Unsupported)
    }
}

/// Whether this process runs from an MSIX package.
fn is_packaged() -> bool {
    let mut len = 0;
    // SAFETY: with a length of zero, it only writes the length that the name would need.
    let error = unsafe { GetCurrentPackageFullName(&mut len, PWSTR::null()) };
    error != APPMODEL_ERROR_NO_PACKAGE
}

fn find_startup_task(autostart: &Autostart) -> Result<StartupTask> {
    let id = autostart
        .startup_task_id
        .as_ref()
        .ok_or(Error::Unsupported)?;
    Ok(StartupTask::GetAsync(&HSTRING::from(id))?.get()?)
}

/// The command that starts the app.
fn get_command(autostart: &Autostart) -> Result<String> {
    let program = match &autostart.program {
        Some(program) => program.clone(),
        None => env::current_exe()?,
    };
    let program = program.to_str().ok_or(Error::InvalidPath)?;
    let command = format!("\"{program}\" {}", autostart.argument);
    if command.encode_utf16().count() > MAX_COMMAND_LEN {
        return Err(Error::InvalidPath);
    }
    Ok(command)
}

fn write_command(name: &HSTRING, command: &str) -> Result<()> {
    let value: Vec<u16> = command.encode_utf16().chain([0]).collect();
    // SAFETY: the value is valid for the length that we pass, and ends with a NUL.
    check(unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            RUN,
            name,
            REG_SZ.0,
            Some(value.as_ptr().cast()),
            (value.len() * size_of::<u16>()) as u32,
        )
    })
}

/// The value's bytes, whatever its type, or `None` if there's none with this name.
fn read_value(key: PCWSTR, name: &HSTRING) -> Result<Option<Vec<u8>>> {
    let mut len = 0;
    // SAFETY: without a buffer, it only writes the length.
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            name,
            RRF_RT_ANY,
            None,
            None,
            Some(&mut len),
        )
    };
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    check(result)?;
    let mut value = vec![0; len as usize];
    // SAFETY: the buffer is valid for the length that we pass.
    check(unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            name,
            RRF_RT_ANY,
            None,
            Some(value.as_mut_ptr().cast()),
            Some(&mut len),
        )
    })?;
    value.truncate(len as usize);
    Ok(Some(value))
}

fn delete_value(key: PCWSTR, name: &HSTRING) -> Result<()> {
    // SAFETY: both strings are valid and end with a NUL.
    match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key, name) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        result => check(result),
    }
}

fn check(result: WIN32_ERROR) -> Result<()> {
    if result.is_ok() {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(result.0 as i32).into())
    }
}

impl From<windows::core::Error> for Error {
    fn from(error: windows::core::Error) -> Self {
        Self::Platform(error.message().to_string())
    }
}
