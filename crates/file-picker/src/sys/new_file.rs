//! Saving a new file directly into a local directory, used by the desktop and iOS backends.

use std::{fs, io, path::{Path, PathBuf}};
use crate::{
    DialogCallback, DialogOptions, Error, PickedFile, PickedFolder, Result, SaveSource,
};

/// Saves `source` in the folder that the user chose, on a background thread.
///
/// If that folder is gone, this fails instead of creating it again, as the user might have moved it,
/// or it might be on a disk that isn't connected right now.
pub(crate) fn save_to_folder(
    _options: DialogOptions,
    file_name: String,
    source: SaveSource,
    folder: PickedFolder,
    on_completion: DialogCallback,
) -> Result<()> {
    std::thread::spawn(move || {
        let result = folder.path().ok_or(Error::Unsupported).and_then(|dir| {
            create_and_write(dir, &file_name, |path, file| {
                super::write_in_folder(path, || source.write_to(file))
            })
        });
        // The file can be accessed for as long as the folder.
        on_completion(result.map(|file| Some(PickedFile { access: folder.0.access, ..file })));
    });
    Ok(())
}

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
    create_and_write(dir, file_name, |_path, file| write(file))
}

fn create_and_write(
    dir: &Path,
    file_name: &str,
    write: impl FnOnce(&Path, &mut fs::File) -> io::Result<()>,
) -> Result<PickedFile> {
    let (path, mut file) = create_unique_file(dir, file_name)?;
    if let Err(e) = write(&path, &mut file) {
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
