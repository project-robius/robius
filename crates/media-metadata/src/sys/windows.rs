//! Windows reads media files with Media Foundation, on every version that Rust supports.
//!
//! We load it at runtime, as an app that links to it can't even start on the "N" editions of Windows,
//! which only have it if the user installs the Media Feature Pack.

use std::{ffi::c_void, mem::transmute, path::Path, ptr::null_mut, slice, sync::OnceLock, time::Duration};

use windows::{
    core::{w, Error as WindowsError, Interface, Result as WindowsResult, GUID, HRESULT, HSTRING, PCSTR, PCWSTR, PROPVARIANT},
    Win32::{
        Foundation::{E_FAIL, E_POINTER},
        Media::MediaFoundation::{
            IMF2DBuffer2, IMFAttributes, IMFByteStream, IMFMediaType, IMFSample, IMFSourceReader, IMFSourceReaderEx,
            IMFVideoProcessorControl, MF2DBuffer_LockFlags_Read, MFMediaType_Video, MFVideoFormat_RGB32,
            MF_ACCESSMODE_READ, MF_FILE_ACCESSMODE, MF_FILE_FLAGS, MF_FILE_OPENMODE, MF_FILEFLAGS_ALLOW_WRITE_SHARING,
            MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE,
            MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_VIDEO_ROTATION, MF_OPENMODE_FAIL_IF_NOT_EXIST,
            MF_PD_DURATION, MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MF_SOURCE_READER_ALL_STREAMS,
            MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
            MF_SOURCE_READER_MEDIASOURCE, MF_VERSION, ROTATION_NORMAL,
        },
        System::{
            Com::CoIncrementMTAUsage,
            LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
        },
    },
};

use crate::{back_from, pixels, Error, Frame, Metadata, Result, Source};

const FILE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;
const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;

pub(crate) struct Reader {
    mf: &'static MediaFoundation,
    open: Box<dyn Fn() -> WindowsResult<IMFSourceReader> + Send>,
    /// The size at which the video is shown, if there is one.
    video_size: Option<(u32, u32)>,
}

impl Reader {
    pub(crate) fn open(source: Source<'_>) -> Result<(Self, Metadata)> {
        let mf = MediaFoundation::get().ok_or(Error::Unsupported)?;
        let open: Box<dyn Fn() -> _ + Send> = match source {
            Source::Path(path) => {
                // A canonical path can have more than 260 characters, and doesn't depend on the current folder.
                let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
                Box::new(move || mf.open_path(&path))
            }
            Source::Uri(uri) => {
                let uri = uri.to_owned();
                Box::new(move || mf.open_uri(&uri))
            }
        };
        let reader = open().map_err(unreadable)?;
        let duration = unsafe { reader.GetPresentationAttribute(FILE, &MF_PD_DURATION) };
        let duration = duration.and_then(|duration| u64::try_from(&duration)).unwrap_or(0);
        // This is an error if the file has no video.
        let video_size = unsafe { reader.GetNativeMediaType(VIDEO, 0) }.ok().and_then(|video| shown_size(&video));
        let metadata = Metadata {
            duration: (duration > 0).then(|| Duration::from_micros(duration / 10)),
            video_size,
        };
        Ok((Self { mf, open, video_size }, metadata))
    }

    pub(crate) fn frame_at(&self, time: Duration, size: (u32, u32)) -> Result<Frame> {
        let video_size = self.video_size.ok_or_else(|| Error::Unreadable("Windows can't decode its video".into()))?;
        let mut error = Error::Unreadable("it has no pictures".into());
        for start in back_from(time) {
            match self.pixels_at(start, time, video_size) {
                Ok(Some(pixels)) => {
                    let mut frame = pixels::shrink(&pixels, video_size, size);
                    // Windows puts blue first.
                    frame.rgba.chunks_exact_mut(4).for_each(|pixel| pixel.swap(0, 2));
                    return Ok(frame);
                }
                Ok(None) => {}
                Err(reason) => error = unreadable(reason),
            }
        }
        Err(error)
    }

    /// Returns the pixels of the picture that's shown at a time, or else of the last one before that.
    ///
    /// The search begins at the last key frame before `start`, and there might be no picture from there on.
    fn pixels_at(&self, start: Duration, time: Duration, size: (u32, u32)) -> WindowsResult<Option<Vec<u8>>> {
        // Media Foundation's times are in units of 100 nanoseconds.
        let [start, time] = [start, time].map(|time| i64::try_from(time.as_nanos() / 100).unwrap_or(i64::MAX));
        // Windows 11 can't go to another time in some files that it has read a part of, so each search opens the file anew.
        let reader = (self.open)()?;
        self.start_decoding(&reader, size)?;
        unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(start))? };
        last_sample(&reader, start, time)?.map(|sample| copy_pixels(&reader, &sample, size)).transpose()
    }

    /// Has the video decoded to RGB pictures of the given size, which should be the one at which it's shown.
    fn start_decoding(&self, reader: &IMFSourceReader, (width, height): (u32, u32)) -> WindowsResult<()> {
        unsafe {
            let format = self.mf.media_type()?;
            format.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            format.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            // By default, black borders can take the place of lines that aren't meant to be seen.
            format.SetUINT64(&MF_MT_FRAME_SIZE, u64::from(width) << 32 | u64::from(height))?;
            reader.SetCurrentMediaType(VIDEO, None, &format)?;
            // The sound of streams that nobody reads would pile up in memory.
            reader.SetStreamSelection(ALL_STREAMS, false)?;
            reader.SetStreamSelection(VIDEO, true)?;

            // It isn't documented whether pictures are turned upright by default.
            let reader: IMFSourceReaderEx = reader.cast()?;
            for index in 0.. {
                let mut transform = None;
                if reader.GetTransformForStream(VIDEO, index, None, &mut transform).is_err() {
                    break;
                }
                if let Some(Ok(processor)) = transform.map(|transform| transform.cast::<IMFVideoProcessorControl>()) {
                    processor.SetRotation(ROTATION_NORMAL)?;
                }
            }
        }
        Ok(())
    }
}

/// Reads from `start` until the picture that's shown at a time, and returns that one, or else the last one before it.
fn last_sample(reader: &IMFSourceReader, start: i64, time: i64) -> WindowsResult<Option<IMFSample>> {
    let mut last = None;
    loop {
        let (mut flags, mut shown_at, mut sample) = (0, 0, None);
        let read =
            unsafe { reader.ReadSample(VIDEO, 0, None, Some(&mut flags), Some(&mut shown_at), Some(&mut sample)) };
        if let Err(error) = read {
            return if last.is_some() { Ok(last) } else { Err(error) };
        }
        if let Some(sample) = sample {
            if shown_at > time && last.is_none() && start > 0 {
                return Ok(None); // In some fragmented files, Windows goes to the key frame after `start`.
            }
            let duration = unsafe { sample.GetSampleDuration() }.unwrap_or(0).max(1);
            last = Some(sample);
            if shown_at.saturating_add(duration) > time {
                return Ok(last);
            }
        }
        if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 | MF_SOURCE_READERF_ERROR.0) as u32 != 0 {
            return Ok(last);
        }
    }
}

/// Copies the pixels of a picture that has the given size.
fn copy_pixels(reader: &IMFSourceReader, sample: &IMFSample, (width, height): (u32, u32)) -> WindowsResult<Vec<u8>> {
    let row_len = width as usize * 4;
    let mut pixels = Vec::new();
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let buffer_2d = buffer.cast::<IMF2DBuffer2>();
        let (mut data, mut length) = (null_mut(), 0);
        // Where the top row starts, and how far away the next one is, which is negative if the bottom row comes first.
        let (first, pitch) = if let Ok(buffer) = &buffer_2d {
            let (mut top_row, mut pitch) = (null_mut(), 0);
            buffer.Lock2DSize(MF2DBuffer_LockFlags_Read, &mut top_row, &mut pitch, &mut data, &mut length)?;
            (top_row as isize - data as isize, pitch as isize)
        } else {
            let pitch = reader.GetCurrentMediaType(VIDEO)?.GetUINT32(&MF_MT_DEFAULT_STRIDE);
            buffer.Lock(&mut data, None, Some(&mut length))?;
            let pitch = pitch.map_or(-(row_len as isize), |pitch| pitch as i32 as isize);
            (if pitch < 0 { -pitch * (height as isize - 1) } else { 0 }, pitch)
        };
        let data = slice::from_raw_parts(data, length as usize);
        for y in 0..height as isize {
            let start = usize::try_from(first + y * pitch).ok();
            pixels.extend_from_slice(start.and_then(|start| data.get(start..start + row_len)).unwrap_or_default());
        }
        if let Ok(buffer) = &buffer_2d { buffer.Unlock2D()? } else { buffer.Unlock()? }
    }
    if pixels.len() < row_len * height as usize { Err(E_FAIL.into()) } else { Ok(pixels) }
}

/// Returns the size at which a video is shown.
fn shown_size(video: &IMFMediaType) -> Option<(u32, u32)> {
    let (mut width, height) = visible_size(video)?;
    if let Some((pixel_width, pixel_height)) = two_numbers(video, &MF_MT_PIXEL_ASPECT_RATIO) {
        width = (f64::from(width) * f64::from(pixel_width) / f64::from(pixel_height)).round() as u32;
    }
    let is_sideways = unsafe { video.GetUINT32(&MF_MT_VIDEO_ROTATION) }.unwrap_or(0) % 180 == 90;
    Some(if is_sideways { (height, width) } else { (width, height) })
}

/// Returns the size of the part of the pictures that's meant to be seen.
///
/// Many formats store 1080 lines as 1088, for example.
fn visible_size(video: &IMFMediaType) -> Option<(u32, u32)> {
    let stored = two_numbers(video, &MF_MT_FRAME_SIZE)?;
    // This is an `MFVideoArea`, which ends with a width and height.
    let mut area = [0; 16];
    if unsafe { video.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None) }.is_ok() {
        let length = |at: usize| u32::from_le_bytes([area[at], area[at + 1], area[at + 2], area[at + 3]]);
        let (width, height) = (length(8), length(12));
        if (1..=stored.0).contains(&width) && (1..=stored.1).contains(&height) {
            return Some((width, height));
        }
    }
    Some(stored)
}

/// Returns an attribute that consists of two numbers, unless one of them is 0.
fn two_numbers(format: &IMFMediaType, key: &GUID) -> Option<(u32, u32)> {
    let both = unsafe { format.GetUINT64(key) }.ok()?;
    let (first, second) = ((both >> 32) as u32, both as u32);
    (first > 0 && second > 0).then_some((first, second))
}

fn unreadable(error: WindowsError) -> Error {
    Error::Unreadable(error.to_string())
}

/// The functions of Media Foundation that create its objects.
struct MediaFoundation {
    create_attributes: CreateAttributes,
    create_media_type: CreateMediaType,
    create_file: CreateFile,
    create_reader_from_file: CreateReaderFromFile,
    create_reader_from_uri: CreateReaderFromUri,
}

// These are the signatures in Windows' documentation.
type Startup = unsafe extern "system" fn(u32, u32) -> HRESULT;
type CreateAttributes = unsafe extern "system" fn(*mut Option<IMFAttributes>, u32) -> HRESULT;
type CreateMediaType = unsafe extern "system" fn(*mut Option<IMFMediaType>) -> HRESULT;
type CreateFile = unsafe extern "system" fn(
    MF_FILE_ACCESSMODE,
    MF_FILE_OPENMODE,
    MF_FILE_FLAGS,
    PCWSTR,
    *mut Option<IMFByteStream>,
) -> HRESULT;
type CreateReaderFromFile =
    unsafe extern "system" fn(*mut c_void, *mut c_void, *mut Option<IMFSourceReader>) -> HRESULT;
type CreateReaderFromUri = unsafe extern "system" fn(PCWSTR, *mut c_void, *mut Option<IMFSourceReader>) -> HRESULT;

impl MediaFoundation {
    /// Returns Media Foundation, which is loaded and started the first time, or `None` if this PC doesn't have it.
    fn get() -> Option<&'static Self> {
        static MEDIA_FOUNDATION: OnceLock<Option<MediaFoundation>> = OnceLock::new();
        MEDIA_FOUNDATION.get_or_init(|| Self::start().ok()).as_ref()
    }

    fn start() -> WindowsResult<Self> {
        unsafe {
            let platform = LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
            let readers = LoadLibraryExW(w!("mfreadwrite.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
            let function = |library, name: &'static std::ffi::CStr| {
                GetProcAddress(library, PCSTR(name.as_ptr().cast())).ok_or_else(WindowsError::from_win32)
            };
            let startup: Startup = transmute(function(platform, c"MFStartup")?);
            let create_attributes: CreateAttributes = transmute(function(platform, c"MFCreateAttributes")?);
            let create_media_type: CreateMediaType = transmute(function(platform, c"MFCreateMediaType")?);
            let create_file: CreateFile = transmute(function(platform, c"MFCreateFile")?);
            let create_reader_from_file: CreateReaderFromFile =
                transmute(function(readers, c"MFCreateSourceReaderFromByteStream")?);
            let create_reader_from_uri: CreateReaderFromUri =
                transmute(function(readers, c"MFCreateSourceReaderFromURL")?);
            // With this, threads don't need to set up COM before they can use Media Foundation.
            CoIncrementMTAUsage()?;
            startup(MF_VERSION, 0).ok()?;
            Ok(Self {
                create_attributes,
                create_media_type,
                create_file,
                create_reader_from_file,
                create_reader_from_uri,
            })
        }
    }

    /// This doesn't use the path as a URI, which would decode a name like "a%20b.mp4", and then find no such file.
    fn open_path(&self, path: &Path) -> WindowsResult<IMFSourceReader> {
        let (path, options) = (HSTRING::from(path), self.reader_options()?);
        let (mut file, mut reader) = (None, None);
        unsafe {
            // Another program may have the file open, too.
            let flags = MF_FILEFLAGS_ALLOW_WRITE_SHARING;
            let path = PCWSTR(path.as_ptr());
            (self.create_file)(MF_ACCESSMODE_READ, MF_OPENMODE_FAIL_IF_NOT_EXIST, flags, path, &mut file).ok()?;
            let file = file.ok_or(E_POINTER)?;
            (self.create_reader_from_file)(file.as_raw(), options.as_raw(), &mut reader).ok()?;
        }
        Ok(reader.ok_or(E_POINTER)?)
    }

    fn open_uri(&self, uri: &str) -> WindowsResult<IMFSourceReader> {
        let (uri, options) = (HSTRING::from(uri), self.reader_options()?);
        let mut reader = None;
        unsafe { (self.create_reader_from_uri)(PCWSTR(uri.as_ptr()), options.as_raw(), &mut reader).ok()? };
        Ok(reader.ok_or(E_POINTER)?)
    }

    fn reader_options(&self) -> WindowsResult<IMFAttributes> {
        let mut options = None;
        unsafe {
            (self.create_attributes)(&mut options, 1).ok()?;
            let options = options.ok_or(E_POINTER)?;
            // This lets it convert all kinds of pictures to RGB, also those with more than 8 bits per color.
            options.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            Ok(options)
        }
    }

    fn media_type(&self) -> WindowsResult<IMFMediaType> {
        let mut media_type = None;
        unsafe { (self.create_media_type)(&mut media_type).ok()? };
        Ok(media_type.ok_or(E_POINTER)?)
    }
}
