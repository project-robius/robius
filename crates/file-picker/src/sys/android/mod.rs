mod callback;

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Write},
    mem::ManuallyDrop,
    os::fd::FromRawFd,
    path::{Path, PathBuf},
};
use jni::{objects::{JByteArray, JObject, JObjectArray, JString, JValueGen}, JNIEnv};
use crate::{
    DialogCallback, DialogData, DialogOptions, Error, GetDialogData, MediaKind, PickedFile,
    PickedFolder, Result, SaveSource, StartLocation, TempPathCleanup,
};

/// Which document picker to show.
///
/// These must be kept in sync with the same constants in `FilePickerFragment.java`.
#[derive(Clone, Copy)]
enum PickerKind {
    Open = 0,
    Create = 1,
    OpenFolder = 2,
}

/// Maps a well-known folder to its external-storage directory name.
///
/// This is used to supply the `EXTRA_INITIAL_URI` hint on the Java side.
///
/// Returns `None` for `Desktop`, which doesn't exist on Android.
fn android_start_location_dir(location: Option<StartLocation>) -> Option<&'static str> {
    match location? {
        StartLocation::Documents => Some("Documents"),
        // The Downloads folder is named "Download" (singular) in external storage.
        StartLocation::Downloads => Some("Download"),
        StartLocation::Pictures => Some("Pictures"),
        StartLocation::Music => Some("Music"),
        // Android's videos folder is named "Movies".
        StartLocation::Videos => Some("Movies"),
        // Android has no Desktop folder.
        StartLocation::Desktop => None,
    }
}

/// Returns where a picker should start, if the options say so:
/// a folder that the user picked before, or one of the shared storage's folders.
fn initial_location(options: &DialogOptions) -> Option<&str> {
    options.start_folder.as_ref()
        .and_then(|folder| folder.uri())
        .or_else(|| android_start_location_dir(options.start_location))
}

/// Runs `f` with the JNI env and the current activity, which the pickers are shown in.
fn with_activity<T>(f: impl FnOnce(&mut JNIEnv<'_>, &JObject<'_>) -> Result<T>) -> Result<T> {
    robius_android_env::with_activity(|env, activity| in_local_frame(env, activity, f))
        .unwrap_or(Err(Error::AndroidEnvironment))
}

/// Runs `f` with the JNI env and the app's `Context`, which is all that reading files needs.
fn with_context<T>(f: impl FnOnce(&mut JNIEnv<'_>, &JObject<'_>) -> Result<T>) -> Result<T> {
    robius_android_env::with_application_context(|env, context| in_local_frame(env, context, f))
        .unwrap_or(Err(Error::AndroidEnvironment))
}

fn in_local_frame<T>(
    env: &mut JNIEnv<'_>,
    context: &JObject<'_>,
    f: impl FnOnce(&mut JNIEnv<'_>, &JObject<'_>) -> Result<T>,
) -> Result<T> {
    // A thread that native code attached keeps its local references until it detaches,
    // so we free the ones `f` makes.
    let result = env.with_local_frame(16, |env| f(env, context));
    // Don't leave a Java exception pending, as this thread may make more JNI calls.
    if matches!(env.exception_check(), Ok(true)) {
        let _ = env.exception_clear();
    }
    result
}

pub(crate) fn pick_file(options: DialogOptions, on_completion: DialogCallback) -> Result<()> {
    let mime_type = primary_mime_type(options.mime_type.as_deref(), &mime_types(&options));
    show(PickerKind::Open, options, &mime_type, on_completion)
}

pub(crate) fn pick_folder(options: DialogOptions, on_completion: DialogCallback) -> Result<()> {
    show(PickerKind::OpenFolder, options, "", on_completion)
}

/// A URI is all that's needed to access a file or folder again,
/// as the picker's Java side already asked Android to keep the permission for it.
pub(crate) fn to_bookmark(file: &PickedFile) -> Result<String> {
    file.uri().map(str::to_owned).ok_or(Error::Unsupported)
}

pub(crate) fn from_bookmark(bookmark: &str) -> Result<PickedFile> {
    let name = with_context(|env, context| {
        let fragment_class = callback::get_fragment_class(env)?;
        let uri = env.new_string(bookmark)?;
        let name = env.call_static_method(
            fragment_class,
            "pickedName",
            "(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;",
            &[JValueGen::Object(context), JValueGen::Object(uri.as_ref())],
        );
        let name = name.and_then(|name| name.l()).map_err(|error| io_error(env, error))?;
        Ok(callback::optional_jstring(env, &name.into()))
    })?;
    Ok(PickedFile::from_uri_with_metadata(bookmark.to_owned(), name, None, None))
}

pub(crate) fn read_uri_bytes(uri: &str) -> Result<Vec<u8>> {
    with_context(|env, context| read_uri_bytes_inner(env, context, uri))
}

fn read_uri_bytes_inner(
    env: &mut JNIEnv<'_>,
    context: &JObject<'_>,
    uri: &str,
) -> Result<Vec<u8>> {
    let fragment_class = callback::get_fragment_class(env)?;
    let uri_jstring = env.new_string(uri)?;

    let result = env.call_static_method(
        fragment_class,
        "readUriBytes",
        "(Landroid/content/Context;Ljava/lang/String;)[B",
        &[
            JValueGen::Object(context),
            JValueGen::Object(uri_jstring.as_ref()),
        ],
    )?;

    let array_obj = result.l()?;
    if array_obj.is_null() {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("failed to read content URI: {uri}"),
        )));
    }
    let array: JByteArray<'_> = array_obj.into();
    let len = env.get_array_length(&array)? as usize;
    // Allocate the `Vec<u8>` directly and hand JNI a transient `&mut [i8]`
    // view of the same storage. This avoids ever constructing a `Vec<i8>` and
    // transmuting it (which would violate `Vec::from_raw_parts`'s contract).
    let mut bytes = vec![0u8; len];
    // SAFETY: `i8` and `u8` share size and alignment; the slice is only used
    // for the duration of this JNI call and aliases the live `bytes` buffer.
    let view = unsafe { std::slice::from_raw_parts_mut(bytes.as_mut_ptr() as *mut i8, len) };
    env.get_byte_array_region(&array, 0, view)?;
    Ok(bytes)
}

pub(crate) fn app_temp_dir() -> Result<PathBuf> {
    with_context(app_cache_dir_inner)
}

pub(crate) fn copy_uri_to_path(uri: &str, dest: &Path) -> Result<()> {
    let dest = dest.to_str().ok_or(Error::InvalidFileName)?;
    with_context(|env, context| copy_uri_to_path_inner(env, context, uri, dest))
}

fn copy_uri_to_path_inner(
    env: &mut JNIEnv<'_>,
    context: &JObject<'_>,
    uri: &str,
    dest: &str,
) -> Result<()> {
    let fragment_class = callback::get_fragment_class(env)?;
    let uri = env.new_string(uri)?;
    let dest = env.new_string(dest)?;

    let ok = env
        .call_static_method(
            fragment_class,
            "copyUriToFile",
            "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)Z",
            &[
                JValueGen::Object(context),
                JValueGen::Object(uri.as_ref()),
                JValueGen::Object(dest.as_ref()),
            ],
        )?
        .z()?;

    if ok {
        Ok(())
    } else {
        Err(Error::Io(std::io::Error::other(
            "failed to copy content URI to local file",
        )))
    }
}

fn app_cache_dir_inner(env: &mut JNIEnv<'_>, context: &JObject<'_>) -> Result<PathBuf> {
    let file = env
        .call_method(context, "getCacheDir", "()Ljava/io/File;", &[])?
        .l()?;
    if file.is_null() {
        return Err(Error::Io(std::io::Error::other(
            "Context.getCacheDir() returned null",
        )));
    }
    let path = env
        .call_method(&file, "getAbsolutePath", "()Ljava/lang/String;", &[])?
        .l()?;
    let path: JString<'_> = path.into();
    let path = env.get_string(&path)?;
    let path = path
        .to_str()
        .map_err(|_| Error::Io(std::io::Error::other("cache dir path is not valid UTF-8")))?;
    Ok(PathBuf::from(path))
}

pub(crate) fn save_data(
    mut options: DialogOptions,
    get_data: GetDialogData,
    on_completion: DialogCallback,
) -> Result<()> {
    let file_name = options.output_file_name_only()?;
    let mime_type = save_data_mime_type(&options, &file_name);
    options.file_name = Some(file_name);

    // The picker creates the file, and then calls this on a background thread.
    let write_data = move |created: Result<Option<PickedFile>>| {
        on_completion(created.and_then(|file| match file {
            Some(file) => write_picked_file(file, get_data).map(Some),
            None => Ok(None),
        }))
    };
    show(PickerKind::Create, options, &mime_type, Box::new(write_data))
}

/// Writes the data to a file that the user just created, or chose to overwrite.
fn write_picked_file(file: PickedFile, get_data: GetDialogData) -> Result<PickedFile> {
    let uri = file.uri().ok_or(Error::Unsupported)?;
    let written = get_data().and_then(|data| {
        let data = (*data).as_ref();
        write_to_uri(uri, |file| file.write_all(data)).map(|()| data.len() as u64)
    });
    match written {
        Ok(size) => Ok(PickedFile { size: Some(size), ..file }),
        Err(error) => {
            // We delete a new, still empty file, but not one that the user chose to overwrite.
            if file.size() == Some(0) {
                delete_document(uri);
            }
            Err(error)
        }
    }
}

pub(crate) fn save_to_folder(
    options: DialogOptions,
    file_name: String,
    source: SaveSource,
    folder: PickedFolder,
    on_completion: DialogCallback,
) -> Result<()> {
    std::thread::spawn(move || {
        let mime_type = save_data_mime_type(&options, &file_name);
        let result = folder.uri().ok_or(Error::Unsupported).and_then(|folder| {
            let file = create_file_in_folder(folder, &file_name, &mime_type)?;
            let uri = file.uri().ok_or(Error::Unsupported)?;
            if let Err(error) = write_to_uri(uri, |file| source.write_to(file)) {
                delete_document(uri);
                return Err(error);
            }
            Ok(file)
        });
        on_completion(result.map(Some));
    });
    Ok(())
}

/// Creates an empty file in the given folder, with a unique name if `file_name` is already taken.
fn create_file_in_folder(folder: &str, file_name: &str, mime_type: &str) -> Result<PickedFile> {
    with_context(|env, context| {
        let fragment_class = callback::get_fragment_class(env)?;
        let folder = env.new_string(folder)?;
        let file_name = env.new_string(file_name)?;
        let mime_type = env.new_string(mime_type)?;
        let file = env.call_static_method(
            fragment_class,
            "createFileInFolder",
            "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)[Ljava/lang/String;",
            &[
                JValueGen::Object(context),
                JValueGen::Object(folder.as_ref()),
                JValueGen::Object(file_name.as_ref()),
                JValueGen::Object(mime_type.as_ref()),
            ],
        );
        let file: JObjectArray<'_> = file.and_then(|file| file.l())
            .map_err(|error| io_error(env, error))?
            .into();
        let uri = env.get_object_array_element(&file, 0)?.into();
        let name = env.get_object_array_element(&file, 1)?.into();
        let uri = callback::optional_jstring(env, &uri).ok_or(Error::Unknown)?;
        let name = callback::optional_jstring(env, &name);
        Ok(PickedFile::from_uri_with_metadata(uri, name, None, None))
    })
}

/// Lets `write` replace the contents of the file at the given URI.
///
/// Writing from here means that we don't have to copy all of the data into a Java array,
/// which the app's Java heap might be too small for.
fn write_to_uri(uri: &str, write: impl FnOnce(&mut File) -> io::Result<()>) -> Result<()> {
    with_context(|env, context| {
        let resolver = content_resolver(env, context)?;
        let uri = parse_uri(env, uri)?;
        // Since Android 10, "w" alone keeps the rest of a longer file that this overwrites.
        let mode = env.new_string("wt")?;
        let descriptor = env.call_method(
            &resolver,
            "openFileDescriptor",
            "(Landroid/net/Uri;Ljava/lang/String;)Landroid/os/ParcelFileDescriptor;",
            &[JValueGen::Object(&uri), JValueGen::Object(mode.as_ref())],
        );
        let descriptor = descriptor.and_then(|descriptor| descriptor.l())
            .map_err(|error| io_error(env, error))?;
        if descriptor.is_null() {
            return Err(io::Error::from(io::ErrorKind::NotFound).into());
        }
        let fd = env.call_method(&descriptor, "getFd", "()I", &[])?.i()?;
        // SAFETY: `descriptor` is open until we close it below, and this never closes it.
        let mut file = ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
        let written = write(&mut file);

        // The app that provides the file might only save it once we close it like this.
        let closed = match &written {
            Ok(()) => env.call_method(&descriptor, "close", "()V", &[]),
            Err(error) => {
                let message = env.new_string(error.to_string())?;
                env.call_method(
                    &descriptor,
                    "closeWithError",
                    "(Ljava/lang/String;)V",
                    &[JValueGen::Object(message.as_ref())],
                )
            }
        };
        written?;
        closed.map(drop).map_err(|error| io_error(env, error))
    })
}

/// Deletes a file that couldn't be written, as far as that's possible.
fn delete_document(uri: &str) {
    let _ = with_context(|env, context| {
        let resolver = content_resolver(env, context)?;
        let uri = parse_uri(env, uri)?;
        env.call_static_method(
            "android/provider/DocumentsContract",
            "deleteDocument",
            "(Landroid/content/ContentResolver;Landroid/net/Uri;)Z",
            &[JValueGen::Object(&resolver), JValueGen::Object(&uri)],
        )?;
        Ok(())
    });
}

fn content_resolver<'a>(env: &mut JNIEnv<'a>, context: &JObject<'_>) -> Result<JObject<'a>> {
    Ok(env.call_method(
        context,
        "getContentResolver",
        "()Landroid/content/ContentResolver;",
        &[],
    )?.l()?)
}

fn parse_uri<'a>(env: &mut JNIEnv<'a>, uri: &str) -> Result<JObject<'a>> {
    let uri = env.new_string(uri)?;
    Ok(env.call_static_method(
        "android/net/Uri",
        "parse",
        "(Ljava/lang/String;)Landroid/net/Uri;",
        &[JValueGen::Object(uri.as_ref())],
    )?.l()?)
}

/// Turns the exception that a Java method threw for a file into the matching I/O error.
fn io_error(env: &mut JNIEnv<'_>, error: jni::errors::Error) -> Error {
    let exception = match env.exception_occurred() {
        Ok(exception) if !exception.is_null() => exception,
        _ => return error.into(),
    };
    let _ = env.exception_clear();
    let mut is_a = |class: &str| env.is_instance_of(&exception, class).unwrap_or(false);
    // An `IllegalArgumentException` is thrown for a missing file in a folder that the user picked.
    let kind = if is_a("java/io/FileNotFoundException") || is_a("java/lang/IllegalArgumentException") {
        io::ErrorKind::NotFound
    } else if is_a("java/lang/SecurityException") {
        io::ErrorKind::PermissionDenied
    } else {
        io::ErrorKind::Other
    };
    let message = env.call_method(&exception, "toString", "()Ljava/lang/String;", &[])
        .and_then(|message| message.l())
        .ok()
        .and_then(|message| callback::optional_jstring(env, &message.into()))
        .unwrap_or_else(|| error.to_string());
    io::Error::new(kind, message).into()
}

pub(crate) fn pick_media(
    options: DialogOptions,
    media_kind: MediaKind,
    on_completion: DialogCallback,
) -> Result<()> {
    let callback_ptr = Box::into_raw(Box::new(on_completion));

    let result = with_activity(|env, activity| {
        pick_media_inner(env, activity, callback_ptr, media_kind, options.title)
    });
    if result.is_err() {
        // SAFETY: Java will not receive this pointer if `pick_media_inner` fails or never runs.
        let _ = unsafe { Box::from_raw(callback_ptr) };
    }
    result
}

pub(crate) fn save_to_downloads(
    options: DialogOptions,
    source_path: PathBuf,
    on_completion: DialogCallback,
) -> Result<()> {
    let file_name = options.output_file_name(&source_path)?;
    let mime_type = save_mime_type(&options, &source_path);
    let source_path = source_path.to_str().ok_or(Error::InvalidFileName)?;
    start_save_to_downloads(&file_name, &mime_type, source_path, on_completion)
        .map_err(|(error, _on_completion)| error)
}

pub(crate) fn save_data_to_downloads(
    options: DialogOptions,
    data: DialogData,
    on_completion: DialogCallback,
) -> Result<()> {
    let file_name = options.output_file_name_only()?;
    let mime_type = save_data_mime_type(&options, &file_name);

    // The Java side streams a file's contents into Downloads, so we first write the data
    // into a temp file. That avoids copying all of it into a Java byte array,
    // which could exhaust the Java heap for a large file.
    // Writing that temp file is blocking I/O, so we do it on a background thread.
    std::thread::spawn(move || {
        let staged = match stage_temp_file(&file_name, (*data).as_ref()) {
            Ok(staged) => staged,
            Err(e) => return on_completion(Err(e)),
        };
        drop(data);
        let Some(staged_path) = staged.path.to_str().map(str::to_owned) else {
            return on_completion(Err(Error::InvalidFileName));
        };
        // Java reads the temp file until it invokes this callback,
        // so the callback owns the temp file and deletes it afterwards.
        let on_completion: DialogCallback = Box::new(move |result| {
            drop(staged);
            on_completion(result);
        });
        if let Err((error, on_completion)) =
            start_save_to_downloads(&file_name, &mime_type, &staged_path, on_completion)
        {
            on_completion(Err(error));
        }
    });
    Ok(())
}

/// Writes `data` into a new temp file named `file_name`,
/// which is deleted when the returned value is dropped.
fn stage_temp_file(file_name: &str, data: &[u8]) -> Result<TempPathCleanup> {
    let staged = TempPathCleanup { path: crate::unique_temp_dir()?.join(file_name) };
    fs::write(&staged.path, data)?;
    Ok(staged)
}

/// Asks the Java side to save the file at `source_path` into Downloads,
/// which takes ownership of `on_completion` and invokes it once that's done.
///
/// Upon failure, Java never received `on_completion`, so it's returned along with the error.
fn start_save_to_downloads(
    file_name: &str,
    mime_type: &str,
    source_path: &str,
    on_completion: DialogCallback,
) -> std::result::Result<(), (Error, DialogCallback)> {
    let callback_ptr = Box::into_raw(Box::new(on_completion));

    let result = with_activity(|env, activity| {
        save_to_downloads_inner(env, activity, callback_ptr, file_name, mime_type, source_path)
    });

    result.map_err(|error| {
        // SAFETY: Java will not receive this pointer if `save_to_downloads_inner` fails
        // or never runs.
        let on_completion = unsafe { Box::from_raw(callback_ptr) };
        (error, *on_completion)
    })
}

fn show(
    kind: PickerKind,
    options: DialogOptions,
    mime_type: &str,
    on_completion: DialogCallback,
) -> Result<()> {
    let callback_ptr = Box::into_raw(Box::new(on_completion));

    let result = with_activity(|env, activity| {
        show_inner(env, activity, kind, options, mime_type, callback_ptr)
    });
    if result.is_err() {
        // SAFETY: Java will not receive this pointer if `show_inner` fails or never runs.
        let _ = unsafe { Box::from_raw(callback_ptr) };
    }
    result
}

fn show_inner(
    env: &mut JNIEnv<'_>,
    activity: &JObject<'_>,
    kind: PickerKind,
    options: DialogOptions,
    mime_type: &str,
    callback_ptr: *mut DialogCallback,
) -> Result<()> {
    let fragment_class = callback::get_fragment_class(env)?;
    let null = JObject::null();
    let title = options
        .title
        .as_deref()
        .map(|title| env.new_string(title))
        .transpose()?;
    let file_name = options
        .file_name
        .as_deref()
        .map(|file_name| env.new_string(file_name))
        .transpose()?;
    let mime_type = env.new_string(mime_type)?;
    let mime_types = string_array(env, &mime_types(&options))?;
    let initial_location = initial_location(&options)
        .map(|location| env.new_string(location))
        .transpose()?;

    let title = title.as_ref().map(|title| title.as_ref()).unwrap_or(&null);
    let file_name = file_name
        .as_ref()
        .map(|file_name| file_name.as_ref())
        .unwrap_or(&null);
    let mime_types = mime_types
        .as_ref()
        .map(|mime_types| mime_types.as_ref())
        .unwrap_or(&null);
    let initial_location = initial_location
        .as_ref()
        .map(|loc| loc.as_ref())
        .unwrap_or(&null);

    let shown = env.call_static_method(
        fragment_class,
        "show",
        "(Landroid/app/Activity;JILjava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;Ljava/lang/String;)Z",
        &[
            JValueGen::Object(activity),
            JValueGen::Long(callback_ptr as i64),
            JValueGen::Int(kind as i32),
            JValueGen::Object(title),
            JValueGen::Object(file_name),
            JValueGen::Object(&null),
            JValueGen::Object(mime_type.as_ref()),
            JValueGen::Object(mime_types),
            JValueGen::Object(initial_location),
        ],
    )?.z()?;

    shown.then_some(()).ok_or(Error::AlreadyOpen)
}

fn save_to_downloads_inner(
    env: &mut JNIEnv<'_>,
    activity: &JObject<'_>,
    callback_ptr: *mut DialogCallback,
    file_name: &str,
    mime_type: &str,
    source_path: &str,
) -> Result<()> {
    let fragment_class = callback::get_fragment_class(env)?;
    let file_name = env.new_string(file_name)?;
    let mime_type = env.new_string(mime_type)?;
    let source_path = env.new_string(source_path)?;

    let accepted = env.call_static_method(
        fragment_class,
        "saveToDownloads",
        "(Landroid/app/Activity;JLjava/lang/String;Ljava/lang/String;Ljava/lang/String;)Z",
        &[
            JValueGen::Object(activity),
            JValueGen::Long(callback_ptr as i64),
            JValueGen::Object(file_name.as_ref()),
            JValueGen::Object(mime_type.as_ref()),
            JValueGen::Object(source_path.as_ref()),
        ],
    )?.z()?;

    accepted.then_some(()).ok_or(Error::AlreadyOpen)
}

fn pick_media_inner(
    env: &mut JNIEnv<'_>,
    activity: &JObject<'_>,
    callback_ptr: *mut DialogCallback,
    media_kind: MediaKind,
    title: Option<String>,
) -> Result<()> {
    let fragment_class = callback::get_fragment_class(env)?;
    let null = JObject::null();
    let title = title
        .as_deref()
        .map(|title| env.new_string(title))
        .transpose()?;
    let title = title.as_ref().map(|title| title.as_ref()).unwrap_or(&null);

    let shown = env.call_static_method(
        fragment_class,
        "pickMedia",
        "(Landroid/app/Activity;JILjava/lang/String;)Z",
        &[
            JValueGen::Object(activity),
            JValueGen::Long(callback_ptr as i64),
            JValueGen::Int(android_media_kind(media_kind)),
            JValueGen::Object(title),
        ],
    )?.z()?;

    shown.then_some(()).ok_or(Error::AlreadyOpen)
}

fn android_media_kind(media_kind: MediaKind) -> i32 {
    match media_kind {
        MediaKind::Image => 1,
        MediaKind::Video => 2,
        MediaKind::ImageOrVideo => 3,
    }
}

fn mime_types(options: &DialogOptions) -> Vec<String> {
    let mut mime_types = BTreeSet::new();
    if let Some(mime_type) = options.mime_type.as_deref().filter(|mime| !mime.is_empty()) {
        mime_types.insert(mime_type.to_owned());
    }

    for extension in options.filters.iter().flat_map(|f| f.extensions.iter()) {
        let extension = extension.trim_start_matches('.');
        if extension.is_empty() {
            continue;
        }
        for mime in mime_guess::from_ext(extension).iter() {
            mime_types.insert(mime.essence_str().to_owned());
        }
    }

    mime_types.into_iter().collect()
}

fn primary_mime_type(explicit: Option<&str>, mime_types: &[String]) -> String {
    if let Some(mime_type) = explicit.filter(|mime| !mime.is_empty()) {
        return mime_type.to_owned();
    }

    if mime_types.len() == 1 {
        return mime_types[0].clone();
    }

    let mut primary = None;
    for mime_type in mime_types {
        let Some((next_primary, _)) = mime_type.split_once('/') else {
            return "*/*".to_owned();
        };
        match primary {
            Some(primary) if primary != next_primary => return "*/*".to_owned(),
            Some(_) => {}
            None => primary = Some(next_primary),
        }
    }

    primary.map(|primary| format!("{primary}/*"))
        .unwrap_or_else(|| "*/*".to_owned())
}

fn save_mime_type(options: &DialogOptions, source_path: &Path) -> String {
    if let Some(mime_type) = options.mime_type.as_deref().filter(|mime| !mime.is_empty()) {
        return mime_type.to_owned();
    }

    if let Some(mime) = mime_guess::from_path(source_path).first() {
        return mime.essence_str().to_owned();
    }

    primary_mime_type(None, &mime_types(options))
}

fn save_data_mime_type(options: &DialogOptions, file_name: &str) -> String {
    if let Some(mime_type) = options.mime_type.as_deref().filter(|mime| !mime.is_empty()) {
        return mime_type.to_owned();
    }

    if let Some(mime) = mime_guess::from_path(Path::new(file_name)).first() {
        return mime.essence_str().to_owned();
    }

    primary_mime_type(None, &mime_types(options))
}

fn string_array<'a>(env: &mut JNIEnv<'a>, strings: &[String]) -> Result<Option<JObjectArray<'a>>> {
    if strings.is_empty() {
        return Ok(None);
    }

    let array = env.new_object_array(strings.len() as i32, "java/lang/String", JObject::null())?;

    for (index, string) in strings.iter().enumerate() {
        let string = env.new_string(string)?;
        env.set_object_array_element(&array, index as i32, string)?;
    }

    Ok(Some(array))
}
