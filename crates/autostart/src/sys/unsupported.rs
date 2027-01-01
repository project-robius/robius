//! Platforms that don't start apps at login, or not ones like ours (Android, iOS, the web).

use crate::{Autostart, Error, Result, Status};

pub(crate) fn watch_launch(_: &Autostart) {}

pub(crate) fn was_started_at_login() -> bool {
    false
}

pub(crate) fn is_supported(_: &Autostart) -> bool {
    false
}

pub(crate) fn get_status(_: &Autostart) -> Result<Status> {
    Err(Error::Unsupported)
}

pub(crate) fn set_enabled(_: &Autostart, _is_enabled: bool) -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn refresh(_: &Autostart) -> Result<()> {
    Ok(())
}

pub(crate) fn open_settings() -> Result<()> {
    Err(Error::Unsupported)
}
