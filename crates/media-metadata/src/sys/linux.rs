//! Linux reads media files with GStreamer 1.10 or newer, or with FFmpeg 4 or newer if GStreamer can't.
//!
//! We load both at runtime, so an app still starts without them, and needs no development packages to build.

use std::{
    ffi::{c_char, c_int, c_void},
    time::Duration,
};

use crate::{headers, Error, Frame, Metadata, Result, Source};

const RTLD_NOW: c_int = 2;

extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(library: *mut c_void, name: *const c_char) -> *mut c_void;
}

/// Defines a struct of the functions that we need from a library, and how to load them.
macro_rules! functions {
    ($(#[$doc:meta])* $library:ident { $($name:ident: fn($($argument:ty),*) $(-> $result:ty)?;)* }) => {
        $(#[$doc])*
        struct $library {
            $($name: unsafe extern "C" fn($($argument),*) $(-> $result)?,)*
        }

        impl $library {
            fn load(file_name: &std::ffi::CStr) -> Option<Self> {
                // `dlsym` also finds the functions of all the libraries that this one needs.
                let library = unsafe { super::dlopen(file_name.as_ptr(), super::RTLD_NOW) };
                if library.is_null() {
                    return None;
                }
                Some(Self {
                    $($name: {
                        let symbol = unsafe { super::dlsym(library, concat!(stringify!($name), "\0").as_ptr().cast()) };
                        if symbol.is_null() {
                            return None;
                        }
                        // SAFETY: this is how the library's documentation declares it.
                        unsafe {
                            std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($argument),*) $(-> $result)?>(symbol)
                        }
                    },)*
                })
            }
        }
    };
}

mod ffmpeg;
mod gstreamer;

pub(crate) enum Reader {
    GStreamer(gstreamer::Reader),
    Ffmpeg(ffmpeg::Reader),
}

impl Reader {
    pub(crate) fn open(source: Source<'_>) -> Result<(Self, Metadata)> {
        let Source::Path(path) = source else {
            return Err(Error::Unreadable("it isn't a file".into()));
        };
        // GStreamer doesn't always tell us how to turn the pictures, and FFmpeg never does.
        let (headers, orientation) = headers::read(path).unwrap_or_default();
        let gstreamer = gstreamer::Reader::open(path, orientation);
        // GStreamer also opens a file if it can decode just a part of it, e.g., only the sound.
        if matches!(&gstreamer, Ok((reader, metadata)) if metadata.video_size.is_some() || !reader.lacks_decoder) {
            return gstreamer.map(|(reader, metadata)| (Self::GStreamer(reader), metadata));
        }
        match (gstreamer, ffmpeg::Reader::open(path, orientation)) {
            (gstreamer, Ok((reader, mut metadata))) if gstreamer.is_err() || metadata.video_size.is_some() => {
                // FFmpeg 6.1 to 8.0 always say that a video's pixels are square.
                metadata.video_size = headers.video_size.or(metadata.video_size);
                Ok((Self::Ffmpeg(reader), metadata))
            }
            (Err(Error::Unsupported), Err(error)) => Err(error),
            (gstreamer, _) => gstreamer.map(|(reader, metadata)| (Self::GStreamer(reader), metadata)),
        }
    }

    pub(crate) fn frame_at(&self, time: Duration, size: (u32, u32)) -> Result<Frame> {
        match self {
            Self::GStreamer(reader) => reader.frame_at(time, size),
            Self::Ffmpeg(reader) => reader.frame_at(time, size),
        }
    }
}
