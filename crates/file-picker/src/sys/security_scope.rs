//! Access to the files and folders that the user picked, on iOS and in sandboxed macOS apps.
//!
//! These apps can only access other files after the user picked them in a system dialog. A picked
//! URL carries the permission for that, its "security scope", but the path alone doesn't.
//! A bookmark of the URL keeps the permission, even after the app was restarted.

use std::{
    env, fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};
use objc2::{rc::Retained, runtime::Bool, AnyThread};
use objc2_foundation::{
    NSData, NSDataBase64DecodingOptions, NSDataBase64EncodingOptions, NSError,
    NSFileNoSuchFileError, NSFileReadNoPermissionError, NSFileReadNoSuchFileError,
    NSFileWriteNoPermissionError, NSString, NSURLBookmarkCreationOptions,
    NSURLBookmarkResolutionOptions, NSURLLocalizedNameKey, NSURL,
};
use crate::{Access, Error, PickedFile, Result};

/// What our bookmarks start with, unless they're just a path.
const BOOKMARK_PREFIX: &str = "bookmark:";

/// Access to a file or folder that the user picked, which ends when this is dropped.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ScopedAccess {
    pub(super) url: Retained<NSURL>,
    /// The bookmark that `url` was restored from, unless the OS wants a new one.
    bookmark: Option<String>,
}

impl Drop for ScopedAccess {
    fn drop(&mut self) {
        // SAFETY: this is only created after a successful call to start accessing it.
        unsafe { self.url.stopAccessingSecurityScopedResource() }
    }
}

/// Starts accessing the file or folder at `url`.
pub(super) fn access_url(url: Retained<NSURL>, bookmark: Option<String>) -> Result<PickedFile> {
    let path = path_from_url(&url)?;
    // This returns false if the app doesn't need any permission, e.g., for its own files.
    // SAFETY: `ScopedAccess` balances this call.
    let is_scoped = unsafe { url.startAccessingSecurityScopedResource() };
    // A folder can have another name than its path says, e.g., "iCloud Drive".
    let display_name = path.is_dir().then(|| localized_name(&url)).flatten();
    let access = if is_scoped {
        Access::Scoped(Arc::new(ScopedAccess { url, bookmark }))
    } else {
        Access::Allowed
    };
    Ok(PickedFile { display_name, access, ..PickedFile::from_path(path) })
}

pub(crate) fn to_bookmark(file: &PickedFile) -> Result<String> {
    let path = file.path().ok_or(Error::Unsupported)?;
    if is_own_path(path) {
        return own_path_to_bookmark(path);
    }
    let bookmark = match &file.access {
        Access::Allowed => create_bookmark(&*file_url(path)?)?,
        Access::Scoped(access) => {
            let bookmark = match &access.bookmark {
                Some(bookmark) => bookmark.clone(),
                None => create_bookmark(&access.url)?,
            };
            // For a file that was saved in a picked folder, we have the access to that folder.
            match path.strip_prefix(path_from_url(&access.url)?) {
                Ok(file_name) if !file_name.as_os_str().is_empty() => {
                    format!("{bookmark}:{}", path_to_str(file_name)?)
                }
                _ => bookmark,
            }
        }
    };
    Ok(format!("{BOOKMARK_PREFIX}{bookmark}"))
}

pub(crate) fn from_bookmark(bookmark: &str) -> Result<PickedFile> {
    let Some(bookmark) = bookmark.strip_prefix(BOOKMARK_PREFIX) else {
        return Ok(PickedFile::from_path(own_path_from_bookmark(bookmark)));
    };
    let Some((folder, file_name)) = bookmark.split_once(':') else {
        return resolve_bookmark(bookmark);
    };
    let folder = resolve_bookmark(folder)?;
    let path = folder.path().ok_or(Error::Unsupported)?.join(file_name);
    Ok(PickedFile { access: folder.access, ..PickedFile::from_path(path) })
}

fn create_bookmark(url: &NSURL) -> Result<String> {
    // On iOS, a bookmark always includes the permission, so there's no option for it.
    let options = if cfg!(target_os = "macos") {
        NSURLBookmarkCreationOptions::WithSecurityScope
    } else {
        NSURLBookmarkCreationOptions::empty()
    };
    let data = url
        .bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(options, None, None)
        .map_err(|error| io_error(&error))?;
    Ok(data.base64EncodedStringWithOptions(NSDataBase64EncodingOptions::empty()).to_string())
}

fn resolve_bookmark(bookmark: &str) -> Result<PickedFile> {
    let data = NSData::initWithBase64EncodedString_options(
        NSData::alloc(),
        &NSString::from_str(bookmark),
        NSDataBase64DecodingOptions::empty(),
    ).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    // `access_url` starts the access, so it must not start on its own, as that would never end.
    let options = NSURLBookmarkResolutionOptions::WithoutUI | if cfg!(target_os = "macos") {
        NSURLBookmarkResolutionOptions::WithSecurityScope
    } else {
        NSURLBookmarkResolutionOptions::WithoutImplicitStartAccessing
    };
    let mut is_stale = Bool::NO;
    // SAFETY: `is_stale` is a valid pointer.
    let url = unsafe {
        NSURL::URLByResolvingBookmarkData_options_relativeToURL_bookmarkDataIsStale_error(
            &data,
            options,
            None,
            &mut is_stale,
        )
    }.map_err(|error| io_error(&error))?;

    // A bookmark still finds a deleted file or folder in the trash, but there, it counts as gone.
    let is_in_trash = path_from_url(&url)?
        .components()
        .any(|part| matches!(part.as_os_str().to_str(), Some(".Trash" | ".Trashes")));
    if is_in_trash {
        return Err(io::Error::from(io::ErrorKind::NotFound).into());
    }
    access_url(url, (!is_stale.as_bool()).then(|| bookmark.to_owned()))
}

/// Returns whether the app can always access this path, without a bookmark.
fn is_own_path(path: &Path) -> bool {
    // Only a sandboxed macOS app has this variable.
    let is_sandboxed = cfg!(target_os = "ios") || env::var_os("APP_SANDBOX_CONTAINER_ID").is_some();
    !is_sandboxed || path_in_home(path).is_some()
}

fn own_path_to_bookmark(path: &Path) -> Result<String> {
    match path_in_home(path) {
        // iOS can move the app's home folder when it updates the app, so we can't store its path.
        Some(path) if cfg!(target_os = "ios") => Ok(format!("~/{}", path_to_str(path)?)),
        _ => path_to_str(path).map(str::to_owned),
    }
}

fn own_path_from_bookmark(bookmark: &str) -> PathBuf {
    match (bookmark.strip_prefix("~/"), env::var_os("HOME")) {
        (Some(path), Some(home)) => PathBuf::from(home).join(path),
        _ => PathBuf::from(bookmark),
    }
}

/// Returns `path` without the app's home folder, if it's in there.
fn path_in_home(path: &Path) -> Option<&Path> {
    let home = PathBuf::from(env::var_os("HOME")?);
    // The system's dialogs return paths without symlinks, i.e., with "/private/var" for "/var".
    path.strip_prefix(&home)
        .or_else(|_| path.strip_prefix(fs::canonicalize(&home).unwrap_or_default()))
        .ok()
}

fn path_to_str(path: &Path) -> Result<&str> {
    path.to_str().ok_or(Error::InvalidFileName)
}

pub(super) fn file_url(path: &Path) -> Result<Retained<NSURL>> {
    Ok(NSURL::fileURLWithPath(&NSString::from_str(path_to_str(path)?)))
}

fn path_from_url(url: &NSURL) -> Result<PathBuf> {
    let path = url.path().filter(|_| url.isFileURL()).ok_or(Error::Unsupported)?;
    Ok(PathBuf::from(path.to_string()))
}

fn localized_name(url: &NSURL) -> Option<String> {
    let mut name = None;
    // SAFETY: we check the value's type below.
    unsafe { url.getResourceValue_forKey_error(&mut name, NSURLLocalizedNameKey) }.ok()?;
    name?.downcast_ref::<NSString>().map(NSString::to_string)
}

#[allow(non_upper_case_globals)]
pub(super) fn io_error(error: &NSError) -> Error {
    let kind = match (error.domain().to_string().as_str(), error.code()) {
        ("NSCocoaErrorDomain", NSFileNoSuchFileError | NSFileReadNoSuchFileError) => {
            io::ErrorKind::NotFound
        }
        // `NSFileProviderErrorNoSuchItem`: iOS's Files app doesn't have it anymore.
        ("NSFileProviderErrorDomain", -1005) => io::ErrorKind::NotFound,
        ("NSCocoaErrorDomain", NSFileReadNoPermissionError | NSFileWriteNoPermissionError) => {
            io::ErrorKind::PermissionDenied
        }
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, error.localizedDescription().to_string()).into()
}
