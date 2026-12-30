use std::path::PathBuf;

use crate::{
    DialogCallback, DialogData, DialogOptions, Error, GetDialogData, MediaKind, PickedFile,
    PickedFolder, Result, SaveSource,
};

pub(crate) fn read_uri_bytes(_: &str) -> Result<Vec<u8>> {
    Err(Error::Unsupported)
}

pub(crate) fn app_temp_dir() -> std::result::Result<std::path::PathBuf, Error> {
    Err(Error::Unsupported)
}

pub(crate) fn copy_uri_to_path(_: &str, _: &std::path::Path) -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn pick_file(_: DialogOptions, on_completion: DialogCallback) -> Result<()> {
    on_completion(Err(Error::Unsupported));
    Err(Error::Unsupported)
}

pub(crate) fn pick_folder(_: DialogOptions, _: DialogCallback) -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn save_data(
    _: DialogOptions,
    _: GetDialogData,
    on_completion: DialogCallback,
) -> Result<()> {
    on_completion(Err(Error::Unsupported));
    Err(Error::Unsupported)
}

pub(crate) fn save_to_folder(
    _: DialogOptions,
    _: String,
    _: SaveSource,
    _: PickedFolder,
    _: DialogCallback,
) -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn to_bookmark(_: &PickedFile) -> Result<String> {
    Err(Error::Unsupported)
}

pub(crate) fn from_bookmark(_: &str) -> Result<PickedFile> {
    Err(Error::Unsupported)
}

pub(crate) fn pick_media(
    _: DialogOptions,
    _: MediaKind,
    on_completion: DialogCallback,
) -> Result<()> {
    on_completion(Err(Error::Unsupported));
    Err(Error::Unsupported)
}

pub(crate) fn save_to_downloads(
    _: DialogOptions,
    _: PathBuf,
    on_completion: DialogCallback,
) -> Result<()> {
    on_completion(Err(Error::Unsupported));
    Err(Error::Unsupported)
}

pub(crate) fn save_data_to_downloads(
    _: DialogOptions,
    _: DialogData,
    _: DialogCallback,
) -> Result<()> {
    Err(Error::Unsupported)
}
