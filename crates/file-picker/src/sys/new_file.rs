//! Saving a new file directly into a local directory, used by the desktop and iOS backends.

use std::{fs, io, path::{Path, PathBuf}};
use crate::{PickedFile, Result};

/// Creates a new file named `file_name` in `dir` (creating `dir` if needed),
/// and then calls `write` to fill in its contents.
///
/// If that name is already taken, the file gets a unique name like `name (1).ext` instead.
/// If `write` fails, the new file is removed.
pub(super) fn save_new_file(
    dir: &Path,
    file_name: &str,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> Result<PickedFile> {
    fs::create_dir_all(dir)?;
    let (path, mut file) = create_unique_file(dir, file_name)?;
    if let Err(e) = write(&mut file) {
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(e.into());
    }
    Ok(PickedFile::from_path(path))
}

/// Creates a new file in `dir` named `file_name`, or if that name is already taken,
/// a unique variant of it like `name (1).ext`.
///
/// This never overwrites an existing file, even one that was created concurrently.
fn create_unique_file(dir: &Path, file_name: &str) -> io::Result<(PathBuf, fs::File)> {
    const MAX_ATTEMPTS: u32 = 10_000;

    let name = Path::new(file_name);
    let stem = name
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("Untitled");
    let extension = name.extension().and_then(|extension| extension.to_str());

    let mut path = dir.join(file_name);
    for index in 1..=MAX_ATTEMPTS {
        match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let mut unique_name = format!("{stem} ({index})");
                if let Some(extension) = extension {
                    unique_name.push('.');
                    unique_name.push_str(extension);
                }
                path = dir.join(unique_name);
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("too many files named like {file_name:?} already exist"),
    ))
}
