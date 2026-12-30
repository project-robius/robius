use std::{fs, io::{self, Write}, path::{Path, PathBuf}};
use crate::{
    DialogCallback, DialogData, DialogOptions, Error, GetDialogData, PickedFile, MediaKind, Result,
    StartLocation, DEFAULT_IMAGE_EXTENSIONS, DEFAULT_VIDEO_EXTENSIONS,
};
use super::new_file::save_new_file;
pub(crate) use super::new_file::save_to_folder;

// Desktop dialogs always return filesystem paths, so most of these are no-ops.

pub(crate) fn read_uri_bytes(_uri: &str) -> Result<Vec<u8>> {
    Err(Error::Unsupported)
}

pub(crate) fn app_temp_dir() -> Result<PathBuf> {
    Ok(std::env::temp_dir())
}

pub(crate) fn copy_uri_to_path(_uri: &str, _dest: &Path) -> Result<()> {
    Err(Error::Unsupported)
}

/// Shows a native file dialog, then calls the given `callback` with the result `R`.
///
/// The `callback` might block, so it always runs on a background worker thread.
/// This function is safe to run from any thread context. 
fn run_dialog_then<R, D, C>(dialog_fn: D, callback: C)
where
    R: Default + Send + 'static,
    D: FnOnce() -> R + Send + 'static,
    C: FnOnce(R) + Send + 'static,
{
    #[cfg(target_os = "macos")] {
        dispatch2::DispatchQueue::main().exec_async(move || {
            // GCD dispatches the dialog to the main UI thread in a C stack frame,
            // so we need to catch a panic/exception being unwound here
            // to prevent UB (or a process abort).
            let result = std::panic::catch_unwind(
                std::panic::AssertUnwindSafe(dialog_fn)
            ).unwrap_or_default();
            // Post-dialog work may block, so move it off the main thread.
            std::thread::spawn(move || callback(result));
        });
    }
    #[cfg(not(target_os = "macos"))] {
        std::thread::spawn(move || callback(dialog_fn()));
    }
}

pub(crate) fn pick_file(options: DialogOptions, on_completion: DialogCallback) -> Result<()> {
    run_dialog_then(
        move || dialog(options).pick_file().map(PickedFile::from_path),
        move |file| on_completion(Ok(file)),
    );
    Ok(())
}

pub(crate) fn pick_folder(options: DialogOptions, on_completion: DialogCallback) -> Result<()> {
    run_dialog_then(
        move || dialog(options).pick_folder().map(PickedFile::from_path),
        move |folder| on_completion(Ok(folder)),
    );
    Ok(())
}

pub(crate) fn save_data(
    options: DialogOptions,
    get_data: GetDialogData,
    on_completion: DialogCallback,
) -> Result<()> {
    let _ = options.output_file_name_only()?;
    run_dialog_then(
        move || dialog(options).save_file(),
        move |chosen| {
            let result = chosen.map(|path| {
                let data = get_data()?;
                fs::write(&path, (*data).as_ref())?;
                Ok(PickedFile::from_path(path))
            });
            on_completion(result.transpose());
        },
    );
    Ok(())
}

/// Writes to a new file in a folder that the user chose.
pub(super) fn write_in_folder(
    _path: &Path,
    write: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    write()
}

/// On Windows and Linux, a file's path is all that's needed to access it again.
#[cfg(not(target_os = "macos"))]
pub(crate) fn to_bookmark(file: &PickedFile) -> Result<String> {
    let path = file.path().and_then(Path::to_str).ok_or(Error::InvalidFileName)?;
    Ok(path.to_owned())
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn from_bookmark(bookmark: &str) -> Result<PickedFile> {
    Ok(PickedFile::from_path(bookmark.into()))
}

pub(crate) fn pick_media(
    options: DialogOptions,
    media_kind: MediaKind,
    on_completion: DialogCallback,
) -> Result<()> {
    run_dialog_then(
        move || {
            media_dialog(options, media_kind)
                .pick_file()
                .map(PickedFile::from_path)
        },
        move |file| on_completion(Ok(file)),
    );
    Ok(())
}

pub(crate) fn save_to_downloads(
    options: DialogOptions,
    source_path: PathBuf,
    on_completion: DialogCallback,
) -> Result<()> {
    std::thread::spawn(move || {
        let result = save_to_downloads_inner(options, source_path).map(Some);
        on_completion(result);
    });
    Ok(())
}

fn save_to_downloads_inner(options: DialogOptions, source_path: PathBuf) -> Result<PickedFile> {
    let file_name = options.output_file_name(&source_path)?;
    let mut source = fs::File::open(&source_path)?;
    save_new_file(&downloads_dir()?, &file_name, |file| io::copy(&mut source, file).map(drop))
}

pub(crate) fn save_data_to_downloads(
    options: DialogOptions,
    data: DialogData,
    on_completion: DialogCallback,
) -> Result<()> {
    let file_name = options.output_file_name_only()?;
    std::thread::spawn(move || {
        let result = downloads_dir().and_then(|downloads| {
            save_new_file(&downloads, &file_name, |file| file.write_all((*data).as_ref()))
        });
        on_completion(result.map(Some));
    });
    Ok(())
}

/// Returns the user's Downloads directory.
///
/// This falls back to `~/Downloads` if the platform doesn't define one,
/// e.g., on Linux when no XDG download directory is configured.
fn downloads_dir() -> Result<PathBuf> {
    let user_dirs = robius_directories::UserDirs::new().ok_or_else(|| io::Error::new(
        io::ErrorKind::NotFound,
        "couldn't find the Downloads directory",
    ))?;
    Ok(user_dirs.download_dir().map_or_else(
        || user_dirs.home_dir().join("Downloads"),
        Path::to_owned,
    ))
}

fn dialog(options: DialogOptions) -> rfd::FileDialog {
    let mut dialog = rfd::FileDialog::new();
    for filter in options.filters {
        dialog = dialog.add_filter(filter.name, &filter.extensions);
    }
    // An explicit directory wins; otherwise fall back to the well-known-folder hint.
    let initial_dir = options.directory
        .or_else(|| options.start_folder?.0.into_path().filter(|folder| folder.is_dir()))
        .or_else(|| options.start_location.and_then(resolve_start_location));
    if let Some(directory) = initial_dir {
        dialog = dialog.set_directory(directory);
    }
    if let Some(file_name) = options.file_name {
        dialog = dialog.set_file_name(file_name);
    }
    if let Some(title) = options.title {
        dialog = dialog.set_title(title);
    }
    dialog
}

fn resolve_start_location(location: StartLocation) -> Option<PathBuf> {
    let user_dirs = robius_directories::UserDirs::new()?;
    let dir = match location {
        StartLocation::Documents => user_dirs.document_dir(),
        StartLocation::Downloads => user_dirs.download_dir(),
        StartLocation::Pictures  => user_dirs.picture_dir(),
        StartLocation::Music     => user_dirs.audio_dir(),
        StartLocation::Videos    => user_dirs.video_dir(),
        StartLocation::Desktop   => user_dirs.desktop_dir(),
    };
    dir.map(Path::to_owned)
}

fn media_dialog(options: DialogOptions, media_kind: MediaKind) -> rfd::FileDialog {
    let use_defaults = options.filters.is_empty();
    let mut dialog = dialog(options);

    if use_defaults {
        match media_kind {
            MediaKind::Image => {
                dialog = dialog.add_filter("Images", DEFAULT_IMAGE_EXTENSIONS);
            }
            MediaKind::Video => {
                dialog = dialog.add_filter("Videos", DEFAULT_VIDEO_EXTENSIONS);
            }
            MediaKind::ImageOrVideo => {
                dialog = dialog
                    .add_filter("Images", DEFAULT_IMAGE_EXTENSIONS)
                    .add_filter("Videos", DEFAULT_VIDEO_EXTENSIONS);
            }
        }
    }

    dialog
}
