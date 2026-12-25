//! Reads media files with GStreamer.

use std::{
    ffi::{c_char, c_int, c_uint, c_void, CStr, CString},
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr::null_mut,
    sync::OnceLock,
    time::Duration,
};

use crate::{back_from, pixels, turned, Error, Frame, Metadata, Orientation, Result};

/// Plays a file as fast as possible, and passes its pictures to a sink that we take them from.
/// They're in RGBA, and with square pixels. Without a limit, the sink would collect the whole video.
const PIPELINE: &CStr = c"playbin flags=video+audio+deinterlace audio-sink=fakesink video-sink=\"\
    videoconvert ! videoscale ! video/x-raw,format=RGBA,pixel-aspect-ratio=1/1 ! \
    appsink name=pictures sync=false max-buffers=1\"";

/// How long to wait for GStreamer, in nanoseconds.
/// Most files take far less than a second, but a damaged one can make it wait forever.
const TIMEOUT: u64 = 10_000_000_000;

pub(crate) struct Reader {
    gst: &'static Gst,
    pipeline: Object,
    bus: Object,
    video: Option<Video>,
    orientation: Orientation,
    /// Whether there's no decoder for a part of the file, e.g., for its video.
    pub(super) lacks_decoder: bool,
}

struct Video {
    /// This gets all of the pictures.
    sink: Object,
    first_picture: Object,
}

// SAFETY: any thread can use GStreamer's objects.
unsafe impl Send for Reader {}

impl Reader {
    pub(super) fn open(path: &Path, orientation: Orientation) -> Result<(Self, Metadata)> {
        let gst = Gst::get().ok_or(Error::Unsupported)?;
        let invalid = || Error::Unreadable("its location isn't valid".into());
        let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| invalid())?;

        // This fails if one of the plugins that we need isn't installed.
        let mut error = null_mut();
        let pipeline = gst.object(unsafe { (gst.gst_parse_launch)(PIPELINE.as_ptr(), &mut error) });
        let (Some(pipeline), None) = (pipeline, gst.take_error(error)) else {
            return Err(Error::Unsupported);
        };
        unsafe {
            let uri = (gst.gst_filename_to_uri)(path.as_ptr(), null_mut());
            if uri.is_null() {
                return Err(invalid());
            }
            (gst.gst_util_set_object_arg)(pipeline.pointer, c"uri".as_ptr(), uri);
            (gst.g_free)(uri.cast());
        }
        let bus = gst.object(unsafe { (gst.gst_element_get_bus)(pipeline.pointer) }).ok_or(Error::Unsupported)?;
        let mut reader = Self { gst, pipeline, bus, video: None, orientation, lacks_decoder: false };
        // If this fails, it also sends an error to the bus.
        unsafe { (gst.gst_element_set_state)(reader.pipeline.pointer, STATE_PAUSED) };
        reader.wait_for(MESSAGE_ASYNC_DONE)?;
        let duration = reader.duration();

        unsafe { (gst.gst_element_set_state)(reader.pipeline.pointer, STATE_PLAYING) };
        // The sink is only there if it's in use.
        let sink = unsafe { (gst.gst_bin_get_by_name)(reader.pipeline.pointer, c"pictures".as_ptr()) };
        if let Some(sink) = gst.object(sink) {
            reader.video = reader.next_picture(&sink).map(|first_picture| Video { sink, first_picture });
        } else if duration.is_none() {
            // Some audio files, e.g., many MP3s, don't say how long they are, so it only knows at the end.
            // Getting there takes less than a second for an hour of music.
            let _ = reader.wait_for(MESSAGE_EOS);
        }
        let duration = duration.or_else(|| reader.duration());
        let video_size = reader.video.as_ref().and_then(|video| Some(turned(gst.size(&video.first_picture)?, orientation)));
        Ok((reader, Metadata { duration, video_size }))
    }

    pub(super) fn frame_at(&self, time: Duration, size: (u32, u32)) -> Result<Frame> {
        let video = self.video.as_ref().ok_or_else(|| Error::Unreadable("there's no decoder for its video".into()))?;
        for time in back_from(time).take_while(|time| !time.is_zero()) {
            let (nanos, flags) = (i64::try_from(time.as_nanos()).unwrap_or(i64::MAX), SEEK_FLUSH | SEEK_ACCURATE);
            if unsafe { (self.gst.gst_element_seek_simple)(self.pipeline.pointer, FORMAT_TIME, flags, nanos) } == 0 {
                break;
            }
            if let Some(picture) = self.next_picture(&video.sink) {
                return self.to_frame(&picture, size);
            }
            let is_at_end = unsafe { (self.gst.gst_app_sink_is_eos)(video.sink.pointer) } != 0;
            if !is_at_end {
                break; // It took too long.
            }
        }
        self.to_frame(&video.first_picture, size)
    }

    fn duration(&self) -> Option<Duration> {
        let mut nanos = 0;
        unsafe { (self.gst.gst_element_query_duration)(self.pipeline.pointer, FORMAT_TIME, &mut nanos) };
        u64::try_from(nanos).ok().filter(|&nanos| nanos > 0).map(Duration::from_nanos)
    }

    /// Waits until the bus gets a message of the given kind, or an error.
    fn wait_for(&mut self, kind: c_int) -> Result<()> {
        let (gst, kinds) = (self.gst, kind | MESSAGE_ERROR | MESSAGE_ELEMENT);
        loop {
            let message = gst.mini_object(unsafe { (gst.gst_bus_timed_pop_filtered)(self.bus.pointer, TIMEOUT, kinds) });
            let message = message.ok_or_else(|| Error::Unreadable("GStreamer took too long".into()))?;
            match unsafe { (*message.pointer.cast::<Message>()).kind } {
                MESSAGE_ERROR => {
                    let mut error = null_mut();
                    unsafe { (gst.gst_message_parse_error)(message.pointer, &mut error, null_mut()) };
                    return Err(Error::Unreadable(gst.take_error(error).unwrap_or_default()));
                }
                // This is usually about a plugin that isn't installed.
                MESSAGE_ELEMENT => self.lacks_decoder = true,
                _ => return Ok(()),
            }
        }
    }

    /// Waits for the next picture, unless there are no more.
    fn next_picture(&self, sink: &Object) -> Option<Object> {
        self.gst.mini_object(unsafe { (self.gst.gst_app_sink_try_pull_sample)(sink.pointer, TIMEOUT) })
    }

    /// Copies a picture's pixels, scales them to the given size, and brings them upright.
    fn to_frame(&self, picture: &Object, size: (u32, u32)) -> Result<Frame> {
        let wrong_size = || Error::Unreadable("a picture has the wrong size".into());
        let old_size = self.gst.size(picture).ok_or_else(wrong_size)?;
        let buffer = unsafe { (self.gst.gst_sample_get_buffer)(picture.pointer) };
        let mut pixels = vec![0; unsafe { (self.gst.gst_buffer_get_size)(buffer) }];
        let copied = unsafe { (self.gst.gst_buffer_extract)(buffer, 0, pixels.as_mut_ptr().cast(), pixels.len()) };
        // If the size changes within a video, old versions of GStreamer can mix up the sizes when we go to another time.
        if copied != old_size.0 as usize * old_size.1 as usize * 4 {
            return Err(wrong_size());
        }
        let frame = pixels::shrink(&pixels, old_size, turned(size, self.orientation));
        Ok(pixels::bring_upright(frame, self.orientation))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        unsafe { (self.gst.gst_element_set_state)(self.pipeline.pointer, STATE_NULL) };
    }
}

/// An object of GStreamer's that we share the ownership of.
struct Object {
    pointer: *mut c_void,
    unref: unsafe extern "C" fn(*mut c_void),
}

impl Drop for Object {
    fn drop(&mut self) {
        unsafe { (self.unref)(self.pointer) };
    }
}

impl Gst {
    /// Returns GStreamer, which is loaded and started the first time, or `None` if this device doesn't have it.
    fn get() -> Option<&'static Self> {
        static GST: OnceLock<Option<Gst>> = OnceLock::new();
        let start = |gst: &Self| unsafe { (gst.gst_init_check)(null_mut(), null_mut(), null_mut()) } != 0;
        GST.get_or_init(|| Self::load(c"libgstapp-1.0.so.0").filter(start)).as_ref()
    }

    /// Takes over an element or a bus, unless it's null.
    fn object(&self, pointer: *mut c_void) -> Option<Object> {
        (!pointer.is_null()).then(|| Object { pointer, unref: self.gst_object_unref })
    }

    /// Takes over a sample or a message, unless it's null.
    fn mini_object(&self, pointer: *mut c_void) -> Option<Object> {
        (!pointer.is_null()).then(|| Object { pointer, unref: self.gst_mini_object_unref })
    }

    /// Returns an error's message, if there is an error, and frees it.
    fn take_error(&self, error: *mut GError) -> Option<String> {
        if error.is_null() {
            return None;
        }
        unsafe {
            let message = CStr::from_ptr((*error).message).to_string_lossy().into_owned();
            (self.g_error_free)(error);
            Some(message)
        }
    }

    /// Returns the size of a picture.
    fn size(&self, picture: &Object) -> Option<(u32, u32)> {
        unsafe {
            let structure = (self.gst_caps_get_structure)((self.gst_sample_get_caps)(picture.pointer), 0);
            let (mut width, mut height) = (0, 0);
            (self.gst_structure_get_int)(structure, c"width".as_ptr(), &mut width);
            (self.gst_structure_get_int)(structure, c"height".as_ptr(), &mut height);
            (width > 0 && height > 0).then_some((width as u32, height as u32))
        }
    }
}

const STATE_NULL: c_int = 1;
const STATE_PAUSED: c_int = 3;
const STATE_PLAYING: c_int = 4;
const FORMAT_TIME: c_int = 3;
const SEEK_FLUSH: c_int = 1 << 0;
const SEEK_ACCURATE: c_int = 1 << 1;
const MESSAGE_EOS: c_int = 1 << 0;
const MESSAGE_ERROR: c_int = 1 << 1;
const MESSAGE_ELEMENT: c_int = 1 << 15;
const MESSAGE_ASYNC_DONE: c_int = 1 << 21;

#[repr(C)]
struct GError {
    domain: u32,
    code: c_int,
    message: *const c_char,
}

/// The start of a `GstMessage`.
#[repr(C)]
struct Message {
    mini_object: MiniObject,
    kind: c_int,
}

/// A `GstMiniObject`.
#[repr(C)]
struct MiniObject {
    object_type: usize,
    counts_and_flags: [c_int; 3],
    functions: [*const c_void; 3],
    private_number: c_uint,
    private_pointer: *const c_void,
}

functions! {
    /// The functions that we need from GStreamer, and from GLib, which it's built on.
    Gst {
        g_error_free: fn(*mut GError);
        g_free: fn(*mut c_void);
        gst_app_sink_is_eos: fn(*mut c_void) -> c_int;
        gst_app_sink_try_pull_sample: fn(*mut c_void, u64) -> *mut c_void;
        gst_bin_get_by_name: fn(*mut c_void, *const c_char) -> *mut c_void;
        gst_buffer_extract: fn(*mut c_void, usize, *mut c_void, usize) -> usize;
        gst_buffer_get_size: fn(*mut c_void) -> usize;
        gst_bus_timed_pop_filtered: fn(*mut c_void, u64, c_int) -> *mut c_void;
        gst_caps_get_structure: fn(*mut c_void, c_uint) -> *mut c_void;
        gst_element_get_bus: fn(*mut c_void) -> *mut c_void;
        gst_element_query_duration: fn(*mut c_void, c_int, *mut i64) -> c_int;
        gst_element_seek_simple: fn(*mut c_void, c_int, c_int, i64) -> c_int;
        gst_element_set_state: fn(*mut c_void, c_int) -> c_int;
        gst_filename_to_uri: fn(*const c_char, *mut *mut GError) -> *mut c_char;
        gst_init_check: fn(*mut c_int, *mut *mut *mut c_char, *mut *mut GError) -> c_int;
        gst_message_parse_error: fn(*mut c_void, *mut *mut GError, *mut *mut c_char);
        gst_mini_object_unref: fn(*mut c_void);
        gst_object_unref: fn(*mut c_void);
        gst_parse_launch: fn(*const c_char, *mut *mut GError) -> *mut c_void;
        gst_sample_get_buffer: fn(*mut c_void) -> *mut c_void;
        gst_sample_get_caps: fn(*mut c_void) -> *mut c_void;
        gst_structure_get_int: fn(*mut c_void, *const c_char, *mut c_int) -> c_int;
        gst_util_set_object_arg: fn(*mut c_void, *const c_char, *const c_char);
    }
}
