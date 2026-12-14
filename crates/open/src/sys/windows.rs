use std::{marker::PhantomData, path::Path};
use crate::{Result, Error};

use windows::{
    core::{w, HSTRING, PCWSTR},
    Foundation,
    System::Launcher,
    Win32::{
        Foundation::HWND,
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    },
};


pub(crate) struct Uri<'a, 'b> {
    inner: &'a str,
    phantom: PhantomData<&'b ()>,
}

impl<'a, 'b> Uri<'a, 'b> {
    pub(crate) fn new(inner: &'a str) -> Self {
        Self {
            inner,
            phantom: PhantomData,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn action(self, _: &'b str) -> Self {
        self
    }

    pub fn open<F>(self, on_completion: F) -> Result<()>
    where
        F: Fn(bool) + 'static,
    {
        // `LaunchUriAsync` can't open local files, so we ask the shell to open them instead.
        if let Some(path) = crate::file_uri::local_path(self.inner) {
            return open_file(&path, on_completion);
        }

        let win_uri = Foundation::Uri::CreateUri(&HSTRING::from(self.inner))
            .map_err(|_| Error::MalformedUri)?;

        let async_iop = Launcher::LaunchUriAsync(&win_uri).map_err(|_e| {
            #[cfg(feature = "log")]
            log::error!("Failed to call LaunchUriAsync; error: {_e}.");
            crate::Error::Unknown
        })?;
        match async_iop.get() {
            Ok(success) => {
                on_completion(success);
                success.then_some(()).ok_or(Error::NoHandler)
            }
            Err(_e) => {
                #[cfg(feature = "log")]
                log::error!("Failed to open URI. Error: {_e}.");
                Err(Error::Unknown)
            }
        }
    }
}

/// Opens the given local file in the default app for its type.
fn open_file<F>(path: &Path, on_completion: F) -> Result<()>
where
    F: Fn(bool),
{
    let path = HSTRING::from(path);
    // Some shell handlers need COM's single-threaded apartment, which the app's UI thread has.
    // SAFETY: all of these arguments are either valid null-terminated strings or null.
    let result = robius_common::windows::run_on_ui_thread(move |_| unsafe {
        ShellExecuteW(
            HWND::default(),
            w!("open"),
            &path,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    });
    // `ShellExecuteW` returns a value greater than 32 on success, or else an error code.
    let success = result.0 > 32;
    on_completion(success);
    match result.0 {
        _ if success => Ok(()),
        // SE_ERR_FNF or SE_ERR_PNF: the file or a folder in its path doesn't exist.
        2 | 3 => Err(Error::NotFound),
        // SE_ERR_NOASSOC: no app is associated with this type of file.
        31 => Err(Error::NoHandler),
        _code => {
            #[cfg(feature = "log")]
            log::error!("Failed to open file with ShellExecuteW; error code: {_code}.");
            Err(Error::Unknown)
        }
    }
}
