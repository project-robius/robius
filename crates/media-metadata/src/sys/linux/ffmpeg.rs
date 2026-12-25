//! Reads videos with FFmpeg, by way of its filters: those need just a few functions,
//! which have stayed the same for many years, unlike most of FFmpeg.

use std::{
    ffi::{c_char, c_int, c_void, CStr, CString},
    fs::File,
    os::fd::AsRawFd,
    path::Path,
    ptr::{null, null_mut},
    result::Result as StdResult,
    sync::OnceLock,
    time::{Duration, Instant},
};

use crate::{back_from, pixels, turned, Error, Frame, Metadata, Orientation, Result};

/// How long to look for a picture. If the video has few key frames, FFmpeg might have to decode all of it.
const TIMEOUT: Duration = Duration::from_secs(10);

/// How many damaged pictures to skip.
const MAX_ERRORS: usize = 1000;

pub(crate) struct Reader {
    ffmpeg: &'static Ffmpeg,
    file: File,
    orientation: Orientation,
}

impl Reader {
    pub(super) fn open(path: &Path, orientation: Orientation) -> Result<(Self, Metadata)> {
        let ffmpeg = Ffmpeg::get().ok_or(Error::Unsupported)?;
        let reader = Self { ffmpeg, file: File::open(path)?, orientation };
        // The pixels of some videos aren't square.
        let picture = reader.picture_at(Duration::ZERO, "scale=round(iw*sar):ih:eval=frame");
        let metadata = Metadata {
            duration: reader.duration(),
            video_size: picture.as_ref().ok().map(|picture| turned(picture.size(), orientation)),
        };
        match picture {
            Err(error) if metadata.duration.is_none() => Err(error),
            _ => Ok((reader, metadata)),
        }
    }

    pub(super) fn frame_at(&self, time: Duration, size: (u32, u32)) -> Result<Frame> {
        let (width, height) = turned(size, self.orientation);
        let picture = self.picture_at(time, &format!("scale={width}:{height}, format=rgba"))?;
        // We also load versions of FFmpeg that don't exist yet, so this checks that `AvFrame` is still right.
        if picture.size() != (width, height) {
            return Err(Error::Unreadable("FFmpeg's picture has the wrong size".into()));
        }
        Ok(pixels::bring_upright(picture.to_frame(), self.orientation))
    }

    /// Gets the picture that the video shows at the given time, and applies filters to it.
    fn picture_at(&self, time: Duration, filters: &str) -> Result<Picture> {
        let deadline = Instant::now() + TIMEOUT;
        // It's the last one of those until this time. If all of them come later, we take the first one:
        // either the video starts after the sound, or the times in the file don't start at 0.
        let until_time = format!("trim=end={}ms", time.as_millis() + 1);
        let mut error = END_OF_FILE;
        for filter in [&until_time, "trim=end_frame=1"] {
            for start in back_from(time).take_while(|_| Instant::now() < deadline) {
                let last = |options| self.video(start, options, filter)?.last_picture(deadline);
                let picture = last("").or_else(|code| match code {
                    // FFmpeg 6.1 to 8.0 can lose pictures of AV1 videos, unless it decodes them in a single thread.
                    TRY_AGAIN => last(":dec_threads=1"),
                    code => Err(code),
                });
                match picture.and_then(|picture| picture.filter(filters)) {
                    Ok(picture) => return Ok(picture),
                    Err(code) => error = code,
                }
            }
        }
        Err(self.ffmpeg.error(error))
    }

    /// Opens the video at the last key frame before the given time, and applies a filter to it.
    fn video(&self, start: Duration, options: &str, filter: &str) -> StdResult<Graph, c_int> {
        // `V` leaves out cover art. There's no decimal point, because FFmpeg would expect a comma in some languages.
        let (file, millis) = (self.file.as_raw_fd(), start.as_millis());
        let movie = format!("movie=/proc/self/fd/{file}:streams=V:seek_point={millis}/1000{options}");
        Graph::new(self.ffmpeg, &format!("{movie}, {filter}, buffersink@end"))
    }

    fn duration(&self) -> Option<Duration> {
        let file = self.file.as_raw_fd();
        // This opens the sound, or else the video, but it doesn't decode them.
        let mut graphs = ["da, anullsink", "dv, nullsink"]
            .into_iter()
            .filter_map(|streams| Graph::new(self.ffmpeg, &format!("movie=/proc/self/fd/{file}:streams={streams}")).ok());
        graphs.next()?.duration()
    }
}

/// A chain of filters.
struct Graph {
    ffmpeg: &'static Ffmpeg,
    pointer: *mut c_void,
}

impl Graph {
    /// Sets up filters, which are written like on the command line of FFmpeg.
    fn new(ffmpeg: &'static Ffmpeg, filters: &str) -> StdResult<Self, c_int> {
        let filters = CString::new(filters).expect("we don't write zeros");
        let graph = Self { ffmpeg, pointer: unsafe { (ffmpeg.avfilter_graph_alloc)() } };
        if graph.pointer.is_null() {
            return Err(OUT_OF_MEMORY);
        }
        let (parse, config) = (ffmpeg.avfilter_graph_parse_ptr, ffmpeg.avfilter_graph_config);
        check(unsafe { parse(graph.pointer, filters.as_ptr(), null_mut(), null_mut(), null_mut()) })?;
        check(unsafe { config(graph.pointer, null_mut()) })?;
        Ok(graph)
    }

    /// Returns the next picture that gets to `buffersink@end`.
    fn next_picture(&self) -> StdResult<Picture, c_int> {
        let ffmpeg = self.ffmpeg;
        let picture = Picture { ffmpeg, pointer: unsafe { (ffmpeg.av_frame_alloc)() } };
        if picture.pointer.is_null() {
            return Err(OUT_OF_MEMORY);
        }
        unsafe {
            let end = (ffmpeg.avfilter_graph_get_filter)(self.pointer, c"buffersink@end".as_ptr());
            check((ffmpeg.av_buffersink_get_frame)(end, picture.pointer))?;
        }
        Ok(picture)
    }

    /// Returns the last picture until the deadline.
    fn last_picture(&self, deadline: Instant) -> StdResult<Picture, c_int> {
        let (mut last, mut errors) = (Err(END_OF_FILE), 0);
        while errors < MAX_ERRORS && Instant::now() < deadline {
            match self.next_picture() {
                Ok(picture) => last = Ok(picture),
                Err(END_OF_FILE) => break,
                Err(TRY_AGAIN) => return Err(TRY_AGAIN),
                Err(_) => errors += 1,
            }
        }
        last
    }

    /// Returns the length of the file that a `movie` filter opened.
    fn duration(&self) -> Option<Duration> {
        let (movie, command, mut micros) = (c"movie".as_ptr(), c"get_duration".as_ptr(), [0; 32]);
        let send = self.ffmpeg.avfilter_graph_send_command;
        check(unsafe { send(self.pointer, movie, command, null(), micros.as_mut_ptr(), micros.len() as c_int, 0) }).ok()?;
        let micros = unsafe { CStr::from_ptr(micros.as_ptr()) }.to_str().ok()?.parse().ok()?;
        (micros > 0).then(|| Duration::from_micros(micros))
    }
}

impl Drop for Graph {
    fn drop(&mut self) {
        unsafe { (self.ffmpeg.avfilter_graph_free)(&mut self.pointer) };
    }
}

/// A picture that we own.
struct Picture {
    ffmpeg: &'static Ffmpeg,
    pointer: *mut AvFrame,
}

impl Picture {
    fn size(&self) -> (u32, u32) {
        let picture = unsafe { &*self.pointer };
        (picture.width as u32, picture.height as u32)
    }

    /// Applies filters, which are written like on the command line of FFmpeg.
    fn filter(self, filters: &str) -> StdResult<Self, c_int> {
        let ((width, height), format) = (self.size(), unsafe { (*self.pointer).format });
        let start = format!("buffer@start=video_size={width}x{height}:pix_fmt={format}:time_base=1/1000");
        let graph = Graph::new(self.ffmpeg, &format!("{start}, {filters}, buffersink@end"))?;
        unsafe {
            let start = (self.ffmpeg.avfilter_graph_get_filter)(graph.pointer, c"buffer@start".as_ptr());
            check((self.ffmpeg.av_buffersrc_add_frame)(start, self.pointer))?;
        }
        graph.next_picture()
    }

    /// Copies the pixels, which have to be in the format `rgba`, and makes them opaque.
    fn to_frame(&self) -> Frame {
        let (width, height) = self.size();
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height as isize {
            let line = unsafe {
                let AvFrame { data, line_sizes, .. } = &*self.pointer;
                std::slice::from_raw_parts(data[0].offset(y * line_sizes[0] as isize), width as usize * 4)
            };
            rgba.extend(line.chunks_exact(4).flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255]));
        }
        Frame { width, height, rgba }
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        unsafe { (self.ffmpeg.av_frame_free)(&mut self.pointer) };
    }
}

impl Ffmpeg {
    /// Returns FFmpeg, which is loaded the first time, or `None` if this device doesn't have it.
    fn get() -> Option<&'static Self> {
        static FFMPEG: OnceLock<Option<Ffmpeg>> = OnceLock::new();
        let load = || {
            // Version 7 of this library is part of FFmpeg 4, 8 is part of 5, and so on. We also try some future ones.
            let file_names = (7..=20).rev().filter_map(|version| CString::new(format!("libavfilter.so.{version}")).ok());
            let ffmpeg = file_names.into_iter().find_map(|file_name| Self::load(&file_name))?;
            // It writes warnings to stderr, so we turn that off, unless the app uses FFmpeg itself.
            let is_used_by_app = !unsafe { super::dlsym(null_mut(), c"av_log_set_level".as_ptr()) }.is_null();
            if !is_used_by_app {
                unsafe { (ffmpeg.av_log_set_level)(LOG_QUIET) };
            }
            Some(ffmpeg)
        };
        FFMPEG.get_or_init(load).as_ref()
    }

    /// Describes an error code of the `movie` filter.
    fn error(&self, code: c_int) -> Error {
        if code == INVALID_ARGUMENT {
            return Error::Unreadable("it's damaged, or there's no decoder for its video".into());
        }
        let mut message = [0; 128];
        unsafe { (self.av_strerror)(code, message.as_mut_ptr(), message.len()) };
        Error::Unreadable(unsafe { CStr::from_ptr(message.as_ptr()) }.to_string_lossy().into_owned())
    }
}

/// Returns an error code if that's what a function of FFmpeg's returned.
fn check(code: c_int) -> StdResult<(), c_int> {
    if code < 0 { Err(code) } else { Ok(()) }
}

const TRY_AGAIN: c_int = -11;
const OUT_OF_MEMORY: c_int = -12;
const INVALID_ARGUMENT: c_int = -22;
const END_OF_FILE: c_int = -c_int::from_le_bytes(*b"EOF ");
const LOG_QUIET: c_int = -8;

/// The start of an `AVFrame`, which is the same in all versions.
#[repr(C)]
struct AvFrame {
    data: [*const u8; 8],
    line_sizes: [c_int; 8],
    extended_data: *const c_void,
    width: c_int,
    height: c_int,
    sample_count: c_int,
    format: c_int,
}

functions! {
    /// The functions that we need from FFmpeg.
    Ffmpeg {
        av_buffersink_get_frame: fn(*mut c_void, *mut AvFrame) -> c_int;
        av_buffersrc_add_frame: fn(*mut c_void, *mut AvFrame) -> c_int;
        av_frame_alloc: fn() -> *mut AvFrame;
        av_frame_free: fn(*mut *mut AvFrame);
        av_log_set_level: fn(c_int);
        av_strerror: fn(c_int, *mut c_char, usize) -> c_int;
        avfilter_graph_alloc: fn() -> *mut c_void;
        avfilter_graph_config: fn(*mut c_void, *mut c_void) -> c_int;
        avfilter_graph_free: fn(*mut *mut c_void);
        avfilter_graph_get_filter: fn(*mut c_void, *const c_char) -> *mut c_void;
        avfilter_graph_parse_ptr: fn(*mut c_void, *const c_char, *mut c_void, *mut c_void, *mut c_void) -> c_int;
        avfilter_graph_send_command:
            fn(*mut c_void, *const c_char, *const c_char, *const c_char, *mut c_char, c_int, c_int) -> c_int;
    }
}
