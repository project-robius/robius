use std::path::Path;

use jni::objects::{JObject, JThrowable, JValueGen};
use jni::JNIEnv;

use crate::{Error, Result};

pub(crate) struct Uri<'a, 'b> {
    inner: &'a str,
    action: &'b str,
}

impl<'a, 'b> Uri<'a, 'b> {
    pub(crate) fn new(inner: &'a str) -> Self {
        Self {
            inner,
            action: "ACTION_VIEW",
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub(crate) fn action(self, action: &'b str) -> Self {
        Self { action, ..self }
    }

    pub fn open<F>(self, on_completion: F) -> Result<()>
    where
        F: Fn(bool) + 'static,
    {
        let action = self.action;
        let uri = self.inner;
        let res = robius_android_env::with_activity(|env, current_activity| {
            // A thread that native code attached keeps its local references until it detaches,
            // so we free ours here.
            let outcome = env.with_local_frame(16, |env| open_intent(env, current_activity, action, uri));
            // Clear any pending exceptions to avoid misinterpreting stale/wrong exceptions.
            if matches!(env.exception_check(), Ok(true)) {
                let _ = env.exception_clear();
            }
            outcome
        });

        match res {
            Ok(Ok(opened)) => {
                on_completion(opened);
                if opened {
                    Ok(())
                } else {
                    Err(Error::NoHandler)
                }
            }
            Ok(Err(e)) => {
                #[cfg(feature = "log")]
                log::error!("robius-open: failed to start activity: {e:?}");
                Err(e)
            }
            Err(_e) => {
                #[cfg(feature = "log")]
                log::error!(
                    "Couldn't get current activity or JVM/JNI. Did you set up `robius_android_env` correctly?"
                );
                Err(Error::AndroidEnvironment)
            }
        }
    }
}

/// Builds and launches an intent with the given `action` for the given `uri`.
///
/// This catches an `ActivityNotFoundException` and returns it as a no handler error.
///
/// * Returns `Ok(true)` if successfully launched and handled
/// * Returns `Ok(false)` if nothing was able to handle the URI
/// * Returns an `Err` otherwise
fn open_intent<'local>(
    env: &mut JNIEnv<'local>,
    current_activity: &JObject<'_>,
    action: &str,
    uri: &str,
) -> Result<bool> {
    let action = env.get_static_field("android/content/Intent", action, "Ljava/lang/String;")?.l()?;

    // Other apps can't open `file:` URIs, so we open a file in shared storage
    // through its `content:` URI in the media store instead.
    let media_store_uri = match crate::file_uri::local_path(uri) {
        Some(path) => media_store_uri_of(env, current_activity, &path)?,
        None => None,
    };
    let (uri, is_content_uri) = match media_store_uri {
        Some(media_store_uri) => (media_store_uri, true),
        None => {
            let is_content_uri = has_scheme(uri, "content");
            let parsed_uri = parse_uri(env, uri)?;
            // Another app would only show an error for a missing file, so we report it here instead.
            if is_content_uri
                && (is_media_store_uri(uri) || is_document_uri(env, current_activity, &parsed_uri)?)
                && !file_exists(env, current_activity, &parsed_uri)?
            {
                return Err(Error::NotFound);
            }
            (parsed_uri, is_content_uri)
        }
    };

    let intent = env.new_object(
        "android/content/Intent",
        "(Ljava/lang/String;Landroid/net/Uri;)V",
        &[JValueGen::Object(&action), JValueGen::Object(&uri)],
    )?;
    if !is_content_uri {
        return Ok(start_activity(env, current_activity, &intent)?.is_none());
    }

    // The other app may only be able to read the URI with this app's permission,
    // which this grants it for as long as it uses the URI.
    let grant_read = env.get_static_field("android/content/Intent", "FLAG_GRANT_READ_URI_PERMISSION", "I")?.i()?;
    env.call_method(&intent, "addFlags", "(I)Landroid/content/Intent;", &[JValueGen::Int(grant_read)])?;
    let mut exception = start_activity(env, current_activity, &intent)?;
    if let Some(e) = &exception {
        // This app can't grant that permission (e.g., it doesn't have it),
        // but the other app might be able to read the URI by itself.
        if env.is_instance_of(e, "java/lang/SecurityException")? {
            env.call_method(&intent, "removeFlags", "(I)V", &[JValueGen::Int(grant_read)])?;
            exception = start_activity(env, current_activity, &intent)?;
        }
    }
    Ok(exception.is_none())
}

/// Starts an activity for the given intent, returning the exception that it threw, if any.
fn start_activity<'local>(
    env: &mut JNIEnv<'local>,
    current_activity: &JObject<'_>,
    intent: &JObject<'_>,
) -> Result<Option<JThrowable<'local>>> {
    match env.call_method(
        current_activity,
        "startActivity",
        "(Landroid/content/Intent;)V",
        &[JValueGen::Object(intent)],
    ) {
        Ok(_) => Ok(None),
        Err(jni::errors::Error::JavaException) => {
            let exception = env.exception_occurred()?;
            env.exception_clear()?;
            Ok(Some(exception))
        }
        Err(other) => Err(Error::Java(other)),
    }
}

fn parse_uri<'local>(env: &mut JNIEnv<'local>, uri: &str) -> Result<JObject<'local>> {
    let string = env.new_string(uri).map_err(|_| Error::MalformedUri)?;
    Ok(env.call_static_method(
        "android/net/Uri",
        "parse",
        "(Ljava/lang/String;)Landroid/net/Uri;",
        &[JValueGen::Object(&string)],
    )?
    .l()?)
}

/// Returns whether the given URI has the given scheme (ignoring case).
fn has_scheme(uri: &str, scheme: &str) -> bool {
    uri.split_once(':').is_some_and(|(uri_scheme, _)| uri_scheme.eq_ignore_ascii_case(scheme))
}

/// Returns whether the given URI is for a file in the media store,
/// e.g., `content://media/external/downloads/42`.
fn is_media_store_uri(uri: &str) -> bool {
    has_scheme(uri, "content") && uri["content:".len()..].starts_with("//media/")
}

/// Returns whether the given `content:` URI is for a file from a documents provider,
/// such as one that the user chose in the system's file picker.
fn is_document_uri(env: &mut JNIEnv<'_>, current_activity: &JObject<'_>, uri: &JObject<'_>) -> Result<bool> {
    Ok(env.call_static_method(
        "android/provider/DocumentsContract",
        "isDocumentUri",
        "(Landroid/content/Context;Landroid/net/Uri;)Z",
        &[JValueGen::Object(current_activity), JValueGen::Object(uri)],
    )?
    .z()?)
}

/// Returns whether the file at the given `content:` URI exists,
/// which is only `false` if its provider says that it doesn't.
fn file_exists(env: &mut JNIEnv<'_>, current_activity: &JObject<'_>, uri: &JObject<'_>) -> Result<bool> {
    let resolver = env.call_method(
        current_activity,
        "getContentResolver",
        "()Landroid/content/ContentResolver;",
        &[],
    )?
    .l()?;
    let mode = env.new_string("r")?;
    let descriptor = env.call_method(
        &resolver,
        "openFileDescriptor",
        "(Landroid/net/Uri;Ljava/lang/String;)Landroid/os/ParcelFileDescriptor;",
        &[JValueGen::Object(uri), JValueGen::Object(&mode)],
    );
    match descriptor {
        Ok(descriptor) => {
            let descriptor = descriptor.l()?;
            if !descriptor.is_null() && env.call_method(&descriptor, "close", "()V", &[]).is_err() {
                env.exception_clear()?;
            }
            Ok(true)
        }
        Err(jni::errors::Error::JavaException) => {
            let exception = env.exception_occurred()?;
            env.exception_clear()?;
            // The latter is for a missing file in a folder that the user picked.
            Ok(!env.is_instance_of(&exception, "java/io/FileNotFoundException")?
                && !env.is_instance_of(&exception, "java/lang/IllegalArgumentException")?)
        }
        Err(other) => Err(Error::Java(other)),
    }
}

/// Returns the `content:` URI in the media store for the file at the given path, if it has one,
/// which it does if it's in shared storage (e.g., the Downloads folder).
fn media_store_uri_of<'local>(
    env: &mut JNIEnv<'local>,
    current_activity: &JObject<'_>,
    path: &Path,
) -> Result<Option<JObject<'local>>> {
    let Some(path) = path.to_str() else { return Ok(None) };
    let volume = env.new_string("external")?;
    let files_uri = env.call_static_method(
        "android/provider/MediaStore$Files",
        "getContentUri",
        "(Ljava/lang/String;)Landroid/net/Uri;",
        &[JValueGen::Object(&volume)],
    )?
    .l()?;
    let resolver = env.call_method(
        current_activity,
        "getContentResolver",
        "()Landroid/content/ContentResolver;",
        &[],
    )?
    .l()?;
    let id_column = env.new_string("_id")?;
    let projection = env.new_object_array(1, "java/lang/String", &id_column)?;
    let selection = env.new_string("_data=?")?;
    let path = env.new_string(path)?;
    let selection_args = env.new_object_array(1, "java/lang/String", &path)?;
    let cursor = match env.call_method(
        &resolver,
        "query",
        "(Landroid/net/Uri;[Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;Ljava/lang/String;)Landroid/database/Cursor;",
        &[
            JValueGen::Object(&files_uri),
            JValueGen::Object(&projection),
            JValueGen::Object(&selection),
            JValueGen::Object(&selection_args),
            JValueGen::Object(&JObject::null()),
        ],
    ) {
        Ok(cursor) => cursor.l()?,
        // E.g., this app isn't allowed to read the media store.
        Err(jni::errors::Error::JavaException) => {
            env.exception_clear()?;
            return Ok(None);
        }
        Err(other) => return Err(Error::Java(other)),
    };
    if cursor.is_null() {
        return Ok(None);
    }
    let id = if env.call_method(&cursor, "moveToFirst", "()Z", &[])?.z()? {
        Some(env.call_method(&cursor, "getLong", "(I)J", &[JValueGen::Int(0)])?.j()?)
    } else {
        None
    };
    env.call_method(&cursor, "close", "()V", &[])?;
    let Some(id) = id else { return Ok(None) };
    let uri = env.call_static_method(
        "android/content/ContentUris",
        "withAppendedId",
        "(Landroid/net/Uri;J)Landroid/net/Uri;",
        &[JValueGen::Object(&files_uri), JValueGen::Long(id)],
    )?
    .l()?;
    Ok(Some(uri))
}
