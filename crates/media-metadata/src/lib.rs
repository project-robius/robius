#![doc = include_str!("../README.md")]

mod error;
mod headers;
#[cfg(any(target_os = "windows", all(target_os = "linux", not(target_env = "ohos"))))]
mod pixels;
mod sys;

use std::{fs::File, io::Read, path::Path, time::Duration};

pub use error::{Error, Result};

/// A video or audio file, opened to get its length, size, and pictures.
pub struct MediaFile {
    metadata: Metadata,
    /// What gets the pictures, or why there's nothing that can.
    reader: Result<sys::Reader>,
}

/// What we know about a file from the start.
#[derive(Default)]
pub(crate) struct Metadata {
    duration: Option<Duration>,
    video_size: Option<(u32, u32)>,
}

/// How to bring a video's pictures upright: mirror them if the first part says so, so that left and right swap places,
/// and then turn them clockwise by 90° so many times.
pub(crate) type Orientation = (bool, u32);

/// Returns the width and height that a picture has after it's brought upright, or needs to have before that.
#[allow(dead_code)] // Most platforms do this on their own.
pub(crate) fn turned<T>((width, height): (T, T), (_, quarter_turns): Orientation) -> (T, T) {
    if quarter_turns % 2 == 1 { (height, width) } else { (width, height) }
}

/// What to open: a file, or whatever a platform URI leads to.
#[derive(Clone, Copy)]
#[allow(dead_code)] // Unsupported platforms don't open URIs.
pub(crate) enum Source<'a> {
    Path(&'a Path),
    Uri(&'a str),
}

impl MediaFile {
    /// Opens the file at the given path.
    ///
    /// This returns an [`Error::Io`] if there's no such file or the app may not read it,
    /// and usually an [`Error::Unreadable`] if neither its length nor its size can be determined.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        // The platforms' own errors rarely say that a file is missing.
        if is_playlist(File::open(path)?)? {
            return Err(Error::Unreadable("it's a playlist".into()));
        }
        Self::open_source(Source::Path(path))
    }

    /// Opens a platform URI, e.g., the `content://` URI of a video that the user picked on Android.
    ///
    /// The other platforms take `file://` URIs.
    pub fn open_uri(uri: &str) -> Result<Self> {
        #[cfg(unix)]
        if let Some(path) = path_of(uri) {
            return Self::open(path);
        }
        Self::open_source(Source::Uri(uri))
    }

    fn open_source(source: Source<'_>) -> Result<Self> {
        let (reader, mut metadata) = match sys::Reader::open(source) {
            Ok((reader, metadata)) => (Ok(reader), metadata),
            Err(error) => (Err(error), Metadata::default()),
        };
        // The platform might not know this kind of file, or have no codec for what's in it.
        // It can also be wrong about the length, especially that of a fragmented MP4 file.
        if let Source::Path(path) = source {
            let (headers, _) = headers::read(path).unwrap_or_default();
            metadata.duration = headers.duration.or(metadata.duration);
            metadata.video_size = metadata.video_size.or(headers.video_size);
        }
        match reader {
            Err(error) if metadata.duration.is_none() && metadata.video_size.is_none() => Err(error),
            reader => Ok(Self { metadata, reader }),
        }
    }

    /// How long the file plays, or `None` if that's unknown.
    pub fn duration(&self) -> Option<Duration> {
        self.metadata.duration
    }

    /// The width and height of the video in pixels, or `None` if the file has no video.
    ///
    /// This is the size at which the video is shown: e.g., a phone's portrait video is taller than it's wide,
    /// though such a file usually stores its pictures on their side.
    pub fn video_size(&self) -> Option<(u32, u32)> {
        self.metadata.video_size
    }

    /// Gets the picture that the video shows at the given time, or one close to it if the platform can't get that one.
    ///
    /// A picture that's bigger than `max_size`, a width and height in pixels, is scaled down to fit in it,
    /// and keeps its aspect ratio. This returns an [`Error::NoVideo`] if the file has no video,
    /// and another error if the platform can't decode it, in which case the length and size are often known anyway.
    pub fn frame_at(&self, time: Duration, max_size: (u32, u32)) -> Result<Frame> {
        let video_size = self.metadata.video_size.ok_or(Error::NoVideo)?;
        let time = self.metadata.duration.map_or(time, |duration| time.min(duration));
        match &self.reader {
            Ok(reader) => reader.frame_at(time, fit_size(video_size, max_size)),
            Err(Error::Unreadable(reason)) => Err(Error::Unreadable(reason.clone())),
            Err(Error::AndroidEnvironment) => Err(Error::AndroidEnvironment),
            Err(_) => Err(Error::Unsupported),
        }
    }

    /// Gets a picture that can stand for the video, e.g., in a list of files or until the video plays.
    ///
    /// This is the video's first picture. But if there's hardly anything to see in that one, like in the black
    /// that many videos fade in from, it's the first picture with a good contrast among the ones
    /// after 1, 3, and 10 seconds, or the one with the most contrast if none of them has that.
    /// It's scaled down to fit in `max_size`, like in [`frame_at`](Self::frame_at).
    pub fn preview(&self, max_size: (u32, u32)) -> Result<Frame> {
        /// Below a quarter of the full contrast, a picture looks nearly like one color.
        const MIN_CONTRAST: u8 = 64;
        /// From here on, a later picture is good enough. One from the middle of a fade-in has less contrast.
        const GOOD_CONTRAST: u8 = 160;

        let mut preview = self.frame_at(Duration::ZERO, max_size)?;
        let mut contrast = preview.contrast();
        if contrast >= MIN_CONTRAST {
            return Ok(preview);
        }
        // Later ones can take long: the platform decodes everything since the last key frame for them.
        for seconds in [1, 3, 10] {
            let Ok(later) = self.frame_at(Duration::from_secs(seconds), max_size) else { continue };
            let later_contrast = later.contrast();
            if later_contrast > contrast {
                (preview, contrast) = (later, later_contrast);
            }
            if contrast >= GOOD_CONTRAST {
                break;
            }
        }
        Ok(preview)
    }
}

/// A picture of a video.
#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    /// The width in pixels.
    pub width: u32,
    /// The height in pixels.
    pub height: u32,
    /// The pixels, row by row from the top left: 4 bytes each, for red, green, blue, and alpha.
    /// The colors are sRGB, and the alpha is always 255.
    pub rgba: Vec<u8>,
}

impl Frame {
    /// How far apart the lowest and the highest value of red, green, or blue are, whichever is the most.
    fn contrast(&self) -> u8 {
        let mut ranges = [(u8::MAX, u8::MIN); 3];
        for pixel in self.rgba.chunks_exact(4) {
            for ((min, max), &value) in ranges.iter_mut().zip(pixel) {
                *min = value.min(*min);
                *max = value.max(*max);
            }
        }
        ranges.iter().map(|(min, max)| max.saturating_sub(*min)).max().unwrap_or(0)
    }
}

/// Returns whether a file is a playlist, whatever its name says.
///
/// Some platforms would open what's in there: other files, or even addresses on the internet.
fn is_playlist(file: File) -> Result<bool> {
    let mut start = Vec::new();
    file.take(1024).read_to_end(&mut start)?;
    let start = String::from_utf8_lossy(&start);
    let start = start.trim_start_matches(|character: char| character.is_whitespace() || character == '\u{feff}');
    // These are HLS, DASH and other XML, FFmpeg's own kind, and SDP.
    Ok(["#EXTM3U", "<", "ffconcat", "v=0"].iter().any(|prefix| start.starts_with(prefix)))
}

/// Returns the path that a `file://` URI leads to.
#[cfg(unix)]
fn path_of(uri: &str) -> Option<std::path::PathBuf> {
    // In front of the path, there may be a host, which is this device.
    let uri = uri.strip_prefix("file://")?.split(['?', '#']).next()?;
    let mut parts = uri[uri.find('/')?..].split('%');
    let mut path = parts.next()?.as_bytes().to_vec();
    for part in parts {
        path.push(u8::from_str_radix(part.get(..2)?, 16).ok()?);
        path.extend_from_slice(&part.as_bytes()[2..]);
    }
    Some(<std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(path).into())
}

/// Returns a time, and then others that are further and further before it, until 0.
///
/// There might be no picture at the given time, e.g., at the end of a file whose sound is longer than its video.
#[allow(dead_code)] // Apple's platforms go back on their own.
pub(crate) fn back_from(time: Duration) -> impl Iterator<Item = Duration> {
    let mut step = Duration::from_millis(100);
    std::iter::successors(Some(time), move |&time| {
        let earlier = time.saturating_sub(step);
        step = step.saturating_mul(2);
        (!time.is_zero()).then_some(earlier)
    })
}

/// Scales a size down to fit in `max_size`, if it's bigger, and keeps its aspect ratio.
fn fit_size((width, height): (u32, u32), (max_width, max_height): (u32, u32)) -> (u32, u32) {
    let scale = f64::min(f64::from(max_width) / f64::from(width), f64::from(max_height) / f64::from(height)).min(1.0);
    let scaled = |length: u32| ((f64::from(length) * scale).round() as u32).max(1);
    (scaled(width), scaled(height))
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Frame").field("width", &self.width).field("height", &self.height).finish_non_exhaustive()
    }
}

// Reading a file takes a while, so apps do it on another thread.
const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<MediaFile>();
};
