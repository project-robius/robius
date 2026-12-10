//! The executable's own icon, saved as the PNG Windows shows with the app's toasts.

use std::path::Path;

use windows::{
    core::HSTRING,
    Win32::{
        Foundation::GENERIC_WRITE,
        Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA,
            IWICImagingFactory, WICBitmapEncoderNoCache,
        },
        System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
        UI::{
            Shell::SHDefExtractIconW,
            WindowsAndMessaging::{DestroyIcon, HICON},
        },
    },
};

use crate::{Error, Result};

/// The size asked for, in pixels; Windows scales the executable's icon to it.
const ICON_SIZE: u32 = 256;

/// Saves the executable's first icon to `path` as a PNG, returning false when it has none.
pub(super) fn save_exe_icon(exe: &Path, path: &Path) -> Result<bool> {
    let mut icon = HICON::default();
    unsafe { SHDefExtractIconW(&HSTRING::from(exe), 0, 0, Some(&mut icon), None, ICON_SIZE) }
        .ok()?;
    if icon.is_invalid() {
        return Ok(false);
    }
    let saved = save_png(icon, path);
    let _ = unsafe { DestroyIcon(icon) };
    saved.map(|()| true)
}

fn save_png(icon: HICON, path: &Path) -> Result<()> {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let bitmap = factory.CreateBitmapFromHICON(icon)?;
        let (mut width, mut height) = (0, 0);
        bitmap.GetSize(&mut width, &mut height)?;

        let stream = factory.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(path), GENERIC_WRITE.0)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.ok_or_else(|| Error::Platform("WIC made no PNG frame".to_owned()))?;
        frame.Initialize(None)?;
        frame.SetSize(width, height)?;
        let mut format = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut format)?;
        frame.WriteSource(&bitmap, std::ptr::null())?;
        frame.Commit()?;
        encoder.Commit()?;
    }
    Ok(())
}
