//! Platforms where the OS never opens URLs in the app, e.g. the web or OpenHarmony.

use crate::{AppUrls, Error, Launch, Result};

pub(crate) fn register(_: &AppUrls) -> Result<Launch> {
    Ok(Launch::Normal)
}

pub(crate) fn opens_this_app(_: &str) -> Result<bool> {
    Err(Error::Unsupported)
}

pub(crate) fn on_app_exit() {}
