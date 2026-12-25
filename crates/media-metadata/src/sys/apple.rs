//! macOS and iOS read media files with AVFoundation, on every version that Rust supports.
//!
//! It goes by a file's extension, so it can't read a file without one.

use std::time::Duration;

use objc2::{
    msg_send,
    rc::{autoreleasepool, Retained},
    AnyThread,
};
use objc2_av_foundation::{
    AVAssetImageGenerator, AVAssetReferenceRestrictions, AVAssetTrack, AVMediaTypeVideo, AVURLAsset,
    AVURLAssetPreferPreciseDurationAndTimingKey, AVURLAssetReferenceRestrictionsKey,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    kCGColorSpaceSRGB, CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo,
};
use objc2_core_media::{kCMTimePositiveInfinity, kCMTimeZero, CMTime};
use objc2_foundation::{ns_string, NSDictionary, NSError, NSNumber, NSString, NSURL};

use crate::{Error, Frame, Metadata, Result, Source};

pub(crate) struct Reader {
    asset: Retained<AVURLAsset>,
    /// When the video starts and stops showing pictures.
    shown: Option<(CMTime, CMTime)>,
}

impl Reader {
    pub(crate) fn open(source: Source<'_>) -> Result<(Self, Metadata)> {
        autoreleasepool(|_| {
            let url = match source {
                Source::Path(path) => NSURL::from_file_path(path),
                Source::Uri(uri) => NSURL::URLWithString(&NSString::from_str(uri)),
            };
            let url = url.ok_or_else(|| Error::Unreadable("its location isn't valid".into()))?;
            // Without the first option, the length of an MP3 file can be a guess that's far off.
            // Without the second one, a file can refer to any other file on this device, and show its pictures.
            let precise = NSNumber::new_bool(true);
            let restrictions = NSNumber::new_usize(AVAssetReferenceRestrictions::ForbidAll.0);
            let options = NSDictionary::from_slices(
                &unsafe { [AVURLAssetPreferPreciseDurationAndTimingKey, AVURLAssetReferenceRestrictionsKey] },
                &[precise.as_ref(), restrictions.as_ref()],
            );
            let asset = unsafe { AVURLAsset::URLAssetWithURL_options(&url, Some(&options)) };
            // This waits until AVFoundation has read what's in the file.
            let tracks = unsafe { asset.tracks() };
            if tracks.is_empty() {
                let mut error: Option<Retained<NSError>> = None;
                let key = ns_string!("tracks");
                let _: isize = unsafe { msg_send![&*asset, statusOfValueForKey: key, error: &mut error] };
                let reason = error.map_or_else(|| "it has no tracks".into(), |error| describe(&error));
                return Err(Error::Unreadable(reason));
            }
            let video = unsafe { AVMediaTypeVideo }
                .and_then(|video| tracks.iter().find(|track| &*unsafe { track.mediaType() } == video));
            // This is NaN if AVFoundation doesn't know.
            let seconds = unsafe { asset.duration().seconds() };
            let metadata = Metadata {
                duration: Duration::try_from_secs_f64(seconds).ok().filter(|duration| !duration.is_zero()),
                video_size: video.as_deref().and_then(shown_size),
            };
            Ok((Self { asset, shown: video.as_deref().and_then(shown_times) }, metadata))
        })
    }

    pub(crate) fn frame_at(&self, time: Duration, size: (u32, u32)) -> Result<Frame> {
        autoreleasepool(|_| {
            let generator =
                unsafe { AVAssetImageGenerator::initWithAsset(AVAssetImageGenerator::alloc(), &self.asset) };
            unsafe { generator.setAppliesPreferredTrackTransform(true) };
            let nanos = i64::try_from(time.as_nanos()).unwrap_or(i64::MAX);
            let mut time = unsafe { CMTime::new(nanos, 1_000_000_000) };
            if let Some((start, end)) = self.shown {
                time = unsafe { time.maximum(start).minimum(end) };
            }
            // If it can't get the exact picture, e.g., due to a damaged part, the nearest key frame has to do.
            let image = copy_image(&generator, time, unsafe { kCMTimeZero })
                .or_else(|_| copy_image(&generator, time, unsafe { kCMTimePositiveInfinity }))
                .map_err(|error| Error::Unreadable(describe(&error)))?;
            to_frame(&image, size)
        })
    }
}

/// Gets the picture at the given time, or one that's at most as far away as the tolerance.
fn copy_image(
    generator: &AVAssetImageGenerator,
    time: CMTime,
    tolerance: CMTime,
) -> std::result::Result<Retained<CGImage>, Retained<NSError>> {
    unsafe {
        generator.setRequestedTimeToleranceBefore(tolerance);
        generator.setRequestedTimeToleranceAfter(tolerance);
        // Its replacement needs macOS 13 or iOS 16, and doesn't wait for the picture.
        #[allow(deprecated)]
        generator.copyCGImageAtTime_actualTime_error(time, std::ptr::null_mut())
    }
}

/// Returns the size at which a video track is shown.
fn shown_size(track: &AVAssetTrack) -> Option<(u32, u32)> {
    let (size, transform) = unsafe { (track.naturalSize(), track.preferredTransform()) };
    // The transform turns the stored pictures upright, so a quarter turn swaps the width and height.
    let width = (transform.a * size.width + transform.c * size.height).abs().round() as u32;
    let height = (transform.b * size.width + transform.d * size.height).abs().round() as u32;
    (width > 0 && height > 0).then_some((width, height))
}

/// Returns when a video track starts and stops showing pictures: e.g., the sound of a phone's video
/// often starts a little earlier. Asking for a picture outside of these times is an error.
fn shown_times(track: &AVAssetTrack) -> Option<(CMTime, CMTime)> {
    let segments = unsafe { track.segments() };
    let mut times = segments
        .iter()
        .filter(|segment| !unsafe { segment.isEmpty() })
        .map(|segment| unsafe { segment.timeMapping() }.target)
        .map(|range| (range.start, unsafe { range.end() }));
    let (start, end) = times.next()?;
    Some((start, times.last().map_or(end, |(_, end)| end)))
}

/// Scales an image to the given size and converts it to sRGB pixels.
// The image generator can also scale, but it's often off by a pixel, and hardly faster.
fn to_frame(image: &CGImage, (width, height): (u32, u32)) -> Result<Frame> {
    // This starts out as opaque black, which a video with transparency is drawn onto.
    let mut rgba = [0, 0, 0, 255].repeat(width as usize * height as usize);
    let color_space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }));
    let context = unsafe {
        CGBitmapContextCreate(
            rgba.as_mut_ptr().cast(),
            width as usize,
            height as usize,
            8,
            width as usize * 4,
            color_space.as_deref(),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    };
    let context = context.ok_or_else(|| Error::Unreadable("its picture couldn't be drawn".into()))?;
    let bounds = CGRect::new(CGPoint::ZERO, CGSize::new(width.into(), height.into()));
    CGContext::draw_image(Some(&context), bounds, Some(image));
    // The context writes to the pixels until it's released.
    drop(context);
    Ok(Frame { width, height, rgba })
}

fn describe(error: &NSError) -> String {
    format!("{} ({} {})", error.localizedDescription(), error.domain(), error.code())
}
