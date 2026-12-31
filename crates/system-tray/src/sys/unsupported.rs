//! Platforms without a system tray, e.g., Android, iOS, and the web.

use crate::{Error, Handler, Icon, MenuItem, Result, TrayIconBuilder};

pub(crate) enum TrayIcon {}

impl TrayIcon {
    pub(crate) fn show(_: TrayIconBuilder, _: Handler) -> Result<Self> {
        Err(Error::Unsupported)
    }

    pub(crate) fn is_visible(&self) -> bool {
        match *self {}
    }

    pub(crate) fn set_icon(&self, _: Icon) {
        match *self {}
    }

    pub(crate) fn set_tooltip(&self, _: String) {
        match *self {}
    }

    pub(crate) fn set_menu(&self, _: Vec<MenuItem>) {
        match *self {}
    }
}
