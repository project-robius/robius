//! Copies of the pictures toasts show whose names don't say their type, named with the type their
//! first bytes call for. A copy stays while any of the app's toasts shows it.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use windows::{
    core::{h, Interface},
    Data::Xml::Dom::{XmlDocument, XmlElement},
};

use super::{delete_file, keep_first_error};
use crate::{check_readable_file, hash_fnv1a, read_image_extension, Result};

/// The copies' folder, inside the app's own.
pub(super) const FOLDER: &str = "images";
/// The extensions that say a toast picture's type.
const EXTENSIONS: [&str; 4] = ["png", "jpg", "jpeg", "gif"];

/// A picture as a toast shows it.
pub(super) struct ToastImage {
    /// The app's own file, or a copy of it named with its type.
    pub(super) path: PathBuf,
    /// The app's file, while the copy still has to be written from it.
    pub(super) copy_from: Option<PathBuf>,
}

impl ToastImage {
    /// The file a toast shows for `image`: the image itself when its name says its type, else a
    /// copy in `folder` named with the type its first bytes call for.
    pub(super) fn new(image: &Path, folder: Option<&Path>) -> Result<Self> {
        check_readable_file(image)?;
        let source = fs::canonicalize(image)?;
        let folder = folder.filter(|_| !says_type(&source));
        // Only the types a toast takes get a copy.
        let extension = folder.and_then(|_| read_type(&source));
        let (Some(folder), Some(extension)) = (folder, extension) else {
            return Ok(Self {
                path: source,
                copy_from: None,
            });
        };
        let metadata = fs::metadata(&source)?;
        // Named for the file and its version, so a changed file gets a copy of its own.
        let modified = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .unwrap_or_default();
        let key = format!(
            "{}|{}|{}",
            source.display(),
            metadata.len(),
            modified.as_nanos()
        );
        let copy = folder.join(format!("{:016x}.{extension}", hash_fnv1a(key.bytes())));
        // One cut short, like by a crash, gets written again.
        let is_copied = fs::metadata(&copy).is_ok_and(|copied| copied.len() == metadata.len());
        Ok(Self {
            path: copy,
            copy_from: (!is_copied).then_some(source),
        })
    }

    /// The file the toast shows, writing the copy first if it isn't there yet. A copy that can't
    /// be written leaves the app's own file.
    pub(super) fn take_path(self) -> PathBuf {
        let Some(source) = self.copy_from else {
            return self.path;
        };
        let written = File::open(&source).and_then(|mut file| {
            if let Some(folder) = self.path.parent() {
                fs::create_dir_all(folder)?;
            }
            io::copy(&mut file, &mut File::create(&self.path)?)
        });
        match written {
            Ok(_) => self.path,
            Err(error) => {
                log_warn!(
                    "showing {} without a copy named with its type: {error}",
                    source.display()
                );
                source
            }
        }
    }
}

/// Fails on a picture whose type a toast doesn't take, by its name or else its first bytes, as
/// [`ToastImage::new`] reads them.
pub(super) fn check_type(image: &Path) -> Result<()> {
    // First, as reading a FIFO's first bytes would wait for a writer.
    check_readable_file(image)?;
    let source = fs::canonicalize(image)?;
    if says_type(&source) || read_type(&source).is_some() {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, "not a PNG, JPEG or GIF").into())
    }
}

/// Whether `source`'s name says a type a toast takes.
fn says_type(source: &Path) -> bool {
    source
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| {
            EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

/// The extension `source`'s first bytes call for, if it's a type a toast takes.
fn read_type(source: &Path) -> Option<&'static str> {
    read_image_extension(source).filter(|extension| EXTENSIONS.contains(extension))
}

/// Deletes the copies in `folder` that none of the toasts in `shown` uses, other than `keep`, and
/// leaves every other file alone.
pub(super) fn remove_copies(folder: &Path, shown: &[XmlDocument], keep: &[&str]) -> Result<()> {
    let mut used: HashSet<String> = keep.iter().map(|name| (*name).to_owned()).collect();
    for content in shown {
        for image in content.GetElementsByTagName(h!("image"))? {
            let uri = image.cast::<XmlElement>()?.GetAttribute(h!("src"))?;
            // A copy's URI ends with its name.
            if let Some((_, name)) = uri.to_string_lossy().rsplit_once('/') {
                used.insert(name.to_owned());
            }
        }
    }
    let entries = match fs::read_dir(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    keep_first_error(entries.map(|entry| {
        let name = entry?.file_name();
        let Some(name) = name.to_str() else {
            return Ok(());
        };
        // Only the names copies get: 16 hex digits and a picture's extension.
        let is_copy = name.split_once('.').is_some_and(|(hash, extension)| {
            hash.len() == 16
                && hash
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                && EXTENSIONS.contains(&extension)
        });
        if is_copy && !used.contains(name) {
            delete_file(&folder.join(name))
        } else {
            Ok(())
        }
    }))
}
