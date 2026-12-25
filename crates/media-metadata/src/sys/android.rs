//! Android reads media files with `MediaMetadataRetriever`, on every version that Rust supports.
//!
//! It does so in one of the system's processes, so a damaged file can't crash the app.

use std::{fs::File, os::fd::AsRawFd, time::Duration};

use jni::{
    errors::{Error as JniError, Result as JniResult},
    objects::{GlobalRef, JObject, JString, JValue},
    JNIEnv,
};

use crate::{back_from, Error, Frame, Metadata, Result, Source};

// These are constants of `MediaMetadataRetriever`.
const METADATA_KEY_DURATION: i32 = 9;
const METADATA_KEY_NUM_TRACKS: i32 = 10;
const METADATA_KEY_VIDEO_WIDTH: i32 = 18;
const METADATA_KEY_VIDEO_HEIGHT: i32 = 19;
const METADATA_KEY_VIDEO_ROTATION: i32 = 24;
const OPTION_CLOSEST_SYNC: i32 = 2;
const OPTION_CLOSEST: i32 = 3;

pub(crate) struct Reader {
    retriever: GlobalRef,
}

impl Reader {
    pub(crate) fn open(source: Source<'_>) -> Result<(Self, Metadata)> {
        // Java gets an open file instead of a path, as `setDataSource` takes a path with a colon for a URL.
        let file = match source {
            Source::Path(path) => Some(File::open(path)?),
            Source::Uri(_) => None,
        };
        with_context(|env, context| {
            let parcel = match (source, &file) {
                (Source::Uri(uri), _) => open_uri(env, context, uri)?,
                (_, file) => {
                    let fd = JValue::Int(file.as_ref().map_or(-1, AsRawFd::as_raw_fd));
                    let signature = "(I)Landroid/os/ParcelFileDescriptor;";
                    env.call_static_method("android/os/ParcelFileDescriptor", "fromFd", signature, &[fd])?.l()?
                }
            };
            let file = env.call_method(&parcel, "getFileDescriptor", "()Ljava/io/FileDescriptor;", &[])?.l()?;
            let retriever = env.new_object("android/media/MediaMetadataRetriever", "()V", &[])?;
            set_data_source(env, &retriever, &file)?;
            let reader = Self { retriever: env.new_global_ref(retriever)? };
            let metadata = reader.metadata(env, &file)?;
            env.call_method(&parcel, "close", "()V", &[])?;
            Ok(metadata.map(|metadata| (reader, metadata)))
        })?
        .ok_or_else(|| Error::Unreadable("it has no tracks".into()))
    }

    /// Gets the file's length and size, or nothing if it has no tracks.
    fn metadata(&self, env: &mut JNIEnv<'_>, file: &JObject<'_>) -> JniResult<Option<Metadata>> {
        if self.number(env, METADATA_KEY_NUM_TRACKS)? == 0 {
            return Ok(None);
        }
        let millis = self.number(env, METADATA_KEY_DURATION)?;
        let mut size = (self.number(env, METADATA_KEY_VIDEO_WIDTH)?, self.number(env, METADATA_KEY_VIDEO_HEIGHT)?);
        if size.0 > 0 && size.1 > 0 {
            // Without this, the video is only squeezed, so it's not worth failing for.
            size = match stretched_size(env, file, size) {
                Ok(size) => size,
                Err(_) => env.exception_clear().map(|()| size)?,
            };
        }
        if self.number(env, METADATA_KEY_VIDEO_ROTATION)? % 180 != 0 {
            size = (size.1, size.0);
        }
        Ok(Some(Metadata {
            duration: (millis > 0).then(|| Duration::from_millis(millis.into())),
            video_size: (size.0 > 0 && size.1 > 0).then_some(size),
        }))
    }

    /// Gets a number from the file's metadata, or 0 if it doesn't have it.
    fn number(&self, env: &mut JNIEnv<'_>, key: i32) -> JniResult<u32> {
        let signature = "(I)Ljava/lang/String;";
        let value = env.call_method(&self.retriever, "extractMetadata", signature, &[JValue::Int(key)])?.l()?;
        if value.is_null() {
            return Ok(0);
        }
        let value = JString::from(value);
        let value = String::from(env.get_string(&value)?);
        Ok(value.parse().unwrap_or(0))
    }

    pub(crate) fn frame_at(&self, time: Duration, size: (u32, u32)) -> Result<Frame> {
        // If nothing else works, e.g., due to a damaged part, the nearest key frame has to do.
        let attempts = back_from(time).map(|time| (time, OPTION_CLOSEST)).chain([(time, OPTION_CLOSEST_SYNC)]);
        with_context(|env, _| {
            for (time, option) in attempts {
                let micros = i64::try_from(time.as_micros()).unwrap_or(i64::MAX);
                let signature = "(JI)Landroid/graphics/Bitmap;";
                let arguments = [JValue::Long(micros), JValue::Int(option)];
                let bitmap = env.call_method(&self.retriever, "getFrameAtTime", signature, &arguments)?.l()?;
                if !bitmap.is_null() {
                    return to_frame(env, bitmap, size).map(Some);
                }
            }
            Ok(None)
        })?
        .ok_or_else(|| Error::Unreadable("it has no picture that this device can decode".into()))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        // If this fails, the garbage collector does it.
        let _ = with_context(|env, _| env.call_method(&self.retriever, "release", "()V", &[]).map(drop));
    }
}

/// Opens a URI as a `ParcelFileDescriptor`.
fn open_uri<'local>(env: &mut JNIEnv<'local>, context: &JObject<'_>, uri: &str) -> JniResult<JObject<'local>> {
    let uri = env.new_string(uri)?;
    let uri = env
        .call_static_method("android/net/Uri", "parse", "(Ljava/lang/String;)Landroid/net/Uri;", &[JValue::Object(&uri)])?
        .l()?;
    let resolver = env.call_method(context, "getContentResolver", "()Landroid/content/ContentResolver;", &[])?.l()?;
    let mode = env.new_string("r")?;
    env.call_method(
        resolver,
        "openFileDescriptor",
        "(Landroid/net/Uri;Ljava/lang/String;)Landroid/os/ParcelFileDescriptor;",
        &[JValue::Object(&uri), JValue::Object(&mode)],
    )?
    .l()
}

fn set_data_source(env: &mut JNIEnv<'_>, reader: &JObject<'_>, file: &JObject<'_>) -> JniResult<()> {
    env.call_method(reader, "setDataSource", "(Ljava/io/FileDescriptor;)V", &[JValue::Object(file)]).map(drop)
}

/// Returns the size at which a video is shown, which is different if its pixels aren't square.
///
/// `MediaMetadataRetriever` applies this to its pictures, but it has no key for it.
fn stretched_size(env: &mut JNIEnv<'_>, file: &JObject<'_>, size: (u32, u32)) -> JniResult<(u32, u32)> {
    // Before Android 7, `MediaExtractor` reads files in the app's own process, where some crash the app.
    if env.get_static_field("android/os/Build$VERSION", "SDK_INT", "I")?.i()? < 24 {
        return Ok(size);
    }
    let extractor = env.new_object("android/media/MediaExtractor", "()V", &[])?;
    set_data_source(env, &extractor, file)?;
    let mut stretched = None;
    for index in 0..env.call_method(&extractor, "getTrackCount", "()I", &[])?.i()? {
        // A file can have hundreds of tracks, so each one's references are freed right away.
        stretched = env.with_local_frame(16, |env| {
            let signature = "(I)Landroid/media/MediaFormat;";
            let format = env.call_method(&extractor, "getTrackFormat", signature, &[JValue::Int(index)])?.l()?;
            let mut number = |key: &str| {
                let key = env.new_string(key)?;
                let key = [JValue::Object(&key)];
                if !env.call_method(&format, "containsKey", "(Ljava/lang/String;)Z", &key)?.z()? {
                    return Ok(0);
                }
                env.call_method(&format, "getInteger", "(Ljava/lang/String;)I", &key)?.i().map(|number| number.max(0) as u32)
            };
            // The retriever also prefers the shape of the pixels to the size.
            let (pixel_width, pixel_height) = (number("sar-width")?, number("sar-height")?);
            if pixel_width > 0 && pixel_height > 0 {
                let width = u64::from(size.0) * u64::from(pixel_width) / u64::from(pixel_height);
                return Ok(Some((width as u32, size.1)));
            }
            let shown = (number("display-width")?, number("display-height")?);
            JniResult::Ok((shown.0 > 0 && shown.1 > 0).then_some(shown))
        })?;
        if stretched.is_some() {
            break;
        }
    }
    env.call_method(&extractor, "release", "()V", &[])?;
    Ok(stretched.unwrap_or(size))
}

/// Scales a `Bitmap` to the given size, and gets its pixels.
fn to_frame<'local>(env: &mut JNIEnv<'local>, mut bitmap: JObject<'local>, size: (u32, u32)) -> JniResult<Frame> {
    let (goal_width, goal_height) = (size.0 as i32, size.1 as i32);
    loop {
        let width = env.call_method(&bitmap, "getWidth", "()I", &[])?.i()?;
        let height = env.call_method(&bitmap, "getHeight", "()I", &[])?.i()?;
        if (width, height) == (goal_width, goal_height) {
            break;
        }
        // Android mixes just 4 pixels into one, so scaling to less than half in one go would skip some.
        let next = [goal_width.max(width / 2), goal_height.max(height / 2)].map(JValue::Int);
        let scaled = env
            .call_static_method(
                "android/graphics/Bitmap",
                "createScaledBitmap",
                "(Landroid/graphics/Bitmap;IIZ)Landroid/graphics/Bitmap;",
                &[JValue::Object(&bitmap), next[0], next[1], JValue::Bool(true.into())],
            )?
            .l()?;
        // A bitmap can be many megabytes, which the garbage collector doesn't always count.
        env.call_method(&bitmap, "recycle", "()V", &[])?;
        bitmap = scaled;
    }
    let mut pixels = vec![0; size.0 as usize * size.1 as usize];
    let array = env.new_int_array(pixels.len() as i32)?;
    let [zero, width, height] = [0, goal_width, goal_height].map(JValue::Int);
    // This converts all kinds of bitmaps to sRGB.
    env.call_method(&bitmap, "getPixels", "([IIIIIII)V", &[JValue::Object(&array), zero, width, zero, zero, width, height])?;
    env.get_int_array_region(&array, 0, &mut pixels)?;
    env.call_method(&bitmap, "recycle", "()V", &[])?;
    let rgba = pixels.into_iter().flat_map(|argb| {
        let [_, red, green, blue] = argb.to_be_bytes();
        [red, green, blue, 255]
    });
    Ok(Frame { width: size.0, height: size.1, rgba: rgba.collect() })
}

/// Runs `run` with the JNI environment and the app's context, and frees the references it makes.
fn with_context<T>(run: impl FnOnce(&mut JNIEnv<'_>, &JObject<'_>) -> JniResult<T>) -> Result<T> {
    robius_android_env::with_application_context(|env, context| {
        env.with_local_frame(32, |env| Ok::<_, JniError>(run(env, context).map_err(|error| describe(env, error))))
    })
    .and_then(|result| result)
    .unwrap_or(Err(Error::AndroidEnvironment))
}

/// Says why a call failed, and clears the exception that it threw, if any.
fn describe(env: &mut JNIEnv<'_>, error: JniError) -> Error {
    let mut exception = || {
        let exception = env.exception_occurred()?;
        env.exception_clear()?;
        let message = env.call_method(exception, "toString", "()Ljava/lang/String;", &[])?.l()?;
        env.get_string(&JString::from(message)).map(String::from)
    };
    let message = matches!(error, JniError::JavaException).then(|| exception().ok()).flatten();
    Error::Unreadable(message.unwrap_or_else(|| error.to_string()))
}
