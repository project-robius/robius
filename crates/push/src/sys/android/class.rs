//! The crate's Java classes, loaded from the dex `build.rs` compiles, the native they call, and
//! Rust's calls into them.

use std::{
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{Mutex, OnceLock},
};

use jni::{
    objects::{GlobalRef, JByteArray, JClass, JObject, JObjectArray, JString, JValue},
    sys::{jint, jlong},
    JNIEnv, NativeMethod,
};

use crate::{lock, Error, Result};

/// Every `.java` file in `src/sys/android/java/robius/push`, compiled by `build.rs`.
const DEX: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/classes.dex"));

/// Enough local references for any one of our calls into Java.
const LOCAL_FRAME_CAPACITY: jint = 32;

const CONTEXT: &str = "Landroid/content/Context;";
const INTENT: &str = "Landroid/content/Intent;";
const STRING: &str = "Ljava/lang/String;";

/// The actions the app's manifest needs receivers for, to get UnifiedPush's and Google Play
/// services' intents. Each stands for all of its kind, which cargo-makepad declares together.
const UNIFIED_PUSH_RECEIVER_ACTION: &str = "org.unifiedpush.android.connector.MESSAGE";
const GMS_RECEIVER_ACTION: &str = "com.google.android.c2dm.intent.RECEIVE";

static PUSH: OnceLock<GlobalRef> = OnceLock::new();
static LOADING: Mutex<()> = Mutex::new(());

/// Google Play services' answer to a registration: its registration id, or its error.
pub(super) type GmsReply = std::result::Result<String, String>;

/// Takes Google Play services' answer to a registration, on Java's thread.
pub(super) type GmsCallback = Box<dyn FnOnce(GmsReply) + Send>;

/// What the device offers for push, as `get_providers` needs it.
pub(super) struct Discovery {
    /// Whether the app's manifest lets UnifiedPush distributors reach it.
    pub(super) has_unified_push_receiver: bool,
    /// The installed distributors as package and name, sorted by name.
    pub(super) distributors: Vec<(String, String)>,
    /// The package that opens UnifiedPush's link: the distributor the user picked, if it's one.
    pub(super) default_distributor: Option<String>,
    /// Whether the app's manifest lets Google Play services reach it.
    pub(super) has_gms_receiver: bool,
    /// Whether Google Play services is installed, in a version we can register with.
    pub(super) is_gms_available: bool,
}

/// What we read of an intent; `None` for what it lacks. Mirrors `Received.java`.
pub(super) struct Received {
    pub(super) action: String,
    pub(super) token: Option<String>,
    pub(super) endpoint: Option<String>,
    pub(super) id: Option<String>,
    pub(super) reason: Option<String>,
    pub(super) distributor: Option<String>,
    pub(super) message: Option<Vec<u8>>,
    pub(super) registration_id: Option<String>,
    pub(super) error: Option<String>,
    pub(super) message_type: Option<String>,
}

pub(super) fn discover() -> Result<Discovery> {
    with_java(|env, context, class| {
        let has_unified_push_receiver =
            has_receiver(env, class, context, UNIFIED_PUSH_RECEIVER_ACTION)?;
        let has_gms_receiver = has_receiver(env, class, context, GMS_RECEIVER_ACTION)?;
        let mut distributors = Vec::new();
        let mut default_distributor = None;
        if has_unified_push_receiver {
            let pairs = env
                .call_static_method(
                    class,
                    "getDistributors",
                    format!("({CONTEXT})[{STRING}"),
                    &[JValue::Object(context)],
                )?
                .l()?;
            let pairs = read_strings(env, &pairs)?;
            distributors = pairs
                .chunks_exact(2)
                .map(|pair| (pair[0].clone(), pair[1].clone()))
                .collect();
            let default = env
                .call_static_method(
                    class,
                    "getDefaultDistributor",
                    format!("({CONTEXT}){STRING}"),
                    &[JValue::Object(context)],
                )?
                .l()?;
            default_distributor = read_string(env, &default)?;
        }
        let is_gms_available = has_gms_receiver
            && env
                .call_static_method(
                    class,
                    "isGmsAvailable",
                    format!("({CONTEXT})Z"),
                    &[JValue::Object(context)],
                )?
                .z()?;
        Ok(Discovery {
            has_unified_push_receiver,
            distributors,
            default_distributor,
            has_gms_receiver,
            is_gms_available,
        })
    })
}

/// The folder for files that Android's backups leave out, since keys don't belong in a backup.
pub(super) fn get_state_dir() -> Result<String> {
    with_java(|env, context, class| {
        let dir = env
            .call_static_method(
                class,
                "getStateDir",
                format!("({CONTEXT}){STRING}"),
                &[JValue::Object(context)],
            )?
            .l()?;
        read_string(env, &dir)?.ok_or_else(|| Error::Platform("Android gave no app folder".into()))
    })
}

pub(super) fn get_package_name() -> Result<String> {
    with_java(|env, context, _| {
        let name = env
            .call_method(context, "getPackageName", format!("(){STRING}"), &[])?
            .l()?;
        read_string(env, &name)?
            .ok_or_else(|| Error::Platform("Android gave no package name".into()))
    })
}

/// Sends UnifiedPush's REGISTER to `distributor`.
pub(super) fn send_register(
    distributor: &str,
    token: &str,
    description: Option<&str>,
    vapid: Option<&str>,
) -> Result<()> {
    with_java(|env, context, class| {
        let distributor = env.new_string(distributor)?;
        let token = env.new_string(token)?;
        let description = build_optional_string(env, description)?;
        let vapid = build_optional_string(env, vapid)?;
        env.call_static_method(
            class,
            "register",
            format!("({CONTEXT}{STRING}{STRING}{STRING}{STRING})V"),
            &[
                JValue::Object(context),
                JValue::Object(&distributor),
                JValue::Object(&token),
                JValue::Object(&description),
                JValue::Object(&vapid),
            ],
        )?;
        Ok(())
    })
}

/// Sends UnifiedPush's UNREGISTER to `distributor`.
pub(super) fn send_unregister(distributor: &str, token: &str) -> Result<()> {
    with_java(|env, context, class| {
        let distributor = env.new_string(distributor)?;
        let token = env.new_string(token)?;
        env.call_static_method(
            class,
            "unregister",
            format!("({CONTEXT}{STRING}{STRING})V"),
            &[
                JValue::Object(context),
                JValue::Object(&distributor),
                JValue::Object(&token),
            ],
        )?;
        Ok(())
    })
}

/// Sends UnifiedPush's MESSAGE_ACK for the message `id` to `distributor`.
pub(super) fn send_acknowledge(distributor: &str, token: &str, id: &str) -> Result<()> {
    with_java(|env, context, class| {
        let distributor = env.new_string(distributor)?;
        let token = env.new_string(token)?;
        let id = env.new_string(id)?;
        env.call_static_method(
            class,
            "acknowledge",
            format!("({CONTEXT}{STRING}{STRING}{STRING})V"),
            &[
                JValue::Object(context),
                JValue::Object(&distributor),
                JValue::Object(&token),
                JValue::Object(&id),
            ],
        )?;
        Ok(())
    })
}

pub(super) fn parse(intent: &GlobalRef) -> Result<Received> {
    with_java(|env, _, class| {
        let received = env
            .call_static_method(
                class,
                "parse",
                format!("({INTENT})Lrobius/push/Received;"),
                &[JValue::Object(intent.as_obj())],
            )?
            .l()?;
        let action = read_string_field(env, &received, "action")?;
        Ok(Received {
            action: action.unwrap_or_default(),
            token: read_string_field(env, &received, "token")?,
            endpoint: read_string_field(env, &received, "endpoint")?,
            id: read_string_field(env, &received, "id")?,
            reason: read_string_field(env, &received, "reason")?,
            distributor: read_string_field(env, &received, "distributor")?,
            message: read_bytes_field(env, &received, "message")?,
            registration_id: read_string_field(env, &received, "registrationId")?,
            error: read_string_field(env, &received, "error")?,
            message_type: read_string_field(env, &received, "messageType")?,
        })
    })
}

/// Asks Google Play services to register `token` with the VAPID key `vapid`. `callback` gets the
/// answer on another thread, unless this fails.
pub(super) fn gms_register(token: &str, vapid: &str, callback: GmsCallback) -> Result<()> {
    let callback = Box::into_raw(Box::new(callback));
    let result = with_java(|env, context, class| {
        let token = env.new_string(token)?;
        let vapid = env.new_string(vapid)?;
        env.call_static_method(
            class,
            "gmsRegister",
            format!("({CONTEXT}{STRING}{STRING}J)V"),
            &[
                JValue::Object(context),
                JValue::Object(&token),
                JValue::Object(&vapid),
                JValue::Long(callback as usize as jlong),
            ],
        )?;
        Ok(())
    });
    if result.is_err() {
        // Java only keeps the callback once the call returns, so it never had it.
        // SAFETY: it came from `Box::into_raw` above, and nothing else took it back.
        drop(unsafe { Box::from_raw(callback) });
    }
    result
}

pub(super) fn gms_unregister(token: &str, vapid: &str) -> Result<()> {
    with_java(|env, context, class| {
        let token = env.new_string(token)?;
        let vapid = env.new_string(vapid)?;
        env.call_static_method(
            class,
            "gmsUnregister",
            format!("({CONTEXT}{STRING}{STRING})V"),
            &[
                JValue::Object(context),
                JValue::Object(&token),
                JValue::Object(&vapid),
            ],
        )?;
        Ok(())
    })
}

/// Tells Google Play services that the broadcast of `intent` arrived.
pub(super) fn gms_acknowledge(intent: &GlobalRef) -> Result<()> {
    call_with_intent("gmsAcknowledge", intent)
}

/// Tells Google Play services that the app has the message `intent` brought.
pub(super) fn gms_mark_handled(intent: &GlobalRef) -> Result<()> {
    call_with_intent("gmsMarkHandled", intent)
}

fn call_with_intent(method: &str, intent: &GlobalRef) -> Result<()> {
    with_java(|env, context, class| {
        env.call_static_method(
            class,
            method,
            format!("({CONTEXT}{INTENT})V"),
            &[JValue::Object(context), JValue::Object(intent.as_obj())],
        )?;
        Ok(())
    })
}

fn has_receiver(
    env: &mut JNIEnv<'_>,
    class: &GlobalRef,
    context: &JObject<'_>,
    action: &str,
) -> Result<bool> {
    let action = env.new_string(action)?;
    Ok(env
        .call_static_method(
            class,
            "hasReceiver",
            format!("({CONTEXT}{STRING})Z"),
            &[JValue::Object(context), JValue::Object(&action)],
        )?
        .z()?)
}

/// Runs `f` with the JNI env, the app's Application context and `Push`, which the first call
/// loads. A Java exception becomes an error, after its stack trace is logged.
fn with_java<T>(
    f: impl FnOnce(&mut JNIEnv<'_>, &JObject<'_>, &GlobalRef) -> Result<T>,
) -> Result<T> {
    robius_android_env::with_application_context(|env, context| {
        let result = env.with_local_frame(LOCAL_FRAME_CAPACITY, |env| {
            let result = get_push_class(env).and_then(|class| f(env, context, class));
            take_exception(env).map_or(result, Err)
        });
        // A frame that couldn't be pushed leaves its OutOfMemoryError pending, which would make
        // every later call on this thread fail.
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_describe();
            let _ = env.exception_clear();
        }
        result
    })
    .map_err(|error| Error::Platform(format!("couldn't reach Android: {error}")))?
}

fn get_push_class(env: &mut JNIEnv<'_>) -> Result<&'static GlobalRef> {
    if let Some(class) = PUSH.get() {
        return Ok(class);
    }
    let _loading = lock(&LOADING);
    if let Some(class) = PUSH.get() {
        return Ok(class);
    }
    let class = load(env)?;
    Ok(PUSH.get_or_init(|| class))
}

/// Loads the dex and registers the native.
fn load(env: &mut JNIEnv<'_>) -> Result<GlobalRef> {
    // SAFETY: the dex lives as long as the process, and Java only reads it.
    let dex = unsafe { env.new_direct_byte_buffer(DEX.as_ptr().cast_mut(), DEX.len()) }?;
    // With a null parent, Android 8 and 9 can't resolve even `java.lang.Object`.
    let parent = env
        .call_static_method(
            "java/lang/ClassLoader",
            "getSystemClassLoader",
            "()Ljava/lang/ClassLoader;",
            &[],
        )?
        .l()?;
    let loader = env.new_object(
        "dalvik/system/InMemoryDexClassLoader",
        "(Ljava/nio/ByteBuffer;Ljava/lang/ClassLoader;)V",
        &[JValue::Object(&dex), JValue::Object(&parent)],
    )?;
    let name = env.new_string("robius.push.Push")?;
    let class = JClass::from(
        env.call_method(
            &loader,
            "loadClass",
            "(Ljava/lang/String;)Ljava/lang/Class;",
            &[JValue::Object(&name)],
        )?
        .l()?,
    );
    // This must be kept in sync with the native `Push.java` declares.
    env.register_native_methods(
        &class,
        &[NativeMethod {
            name: "rustGmsReply".into(),
            sig: format!("(J{STRING}{STRING})V").into(),
            fn_ptr: rust_gms_reply as *mut c_void,
        }],
    )?;
    Ok(env.new_global_ref(class)?)
}

/// Google Play services answered `gms_register`'s request with a registration id or an error.
extern "system" fn rust_gms_reply(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    callback: jlong,
    registration_id: JObject<'_>,
    error: JObject<'_>,
) {
    // Unwinding into Java would abort the process.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `gms_register` made it with `Box::into_raw`, and Java answers each request once.
        let callback = unsafe { Box::from_raw(callback as usize as *mut GmsCallback) };
        let reply = match (
            read_string(&mut env, &registration_id),
            read_string(&mut env, &error),
        ) {
            (_, Ok(Some(error))) => Err(error),
            (Ok(Some(registration_id)), _) => Ok(registration_id),
            (Ok(None), Ok(None)) => Err("INVALID_REPLY".to_owned()),
            (Err(error), _) | (_, Err(error)) => Err(error.to_string()),
        };
        callback(reply);
    }));
    if let Some(error) = take_exception(&mut env) {
        log_warn!("Google Play services' reply left a Java exception behind: {error}");
    }
}

/// Takes a pending Java exception as an error with its message, after logging its stack trace.
fn take_exception(env: &mut JNIEnv<'_>) -> Option<Error> {
    if !env.exception_check().unwrap_or(false) {
        return None;
    }
    let throwable = env.exception_occurred().ok();
    // Prints the stack trace to logcat; ART leaves the exception pending, so it's cleared after.
    let _ = env.exception_describe();
    let _ = env.exception_clear();
    let message = throwable
        .filter(|throwable| !throwable.is_null())
        .and_then(|throwable| {
            let message = env
                .call_method(&throwable, "toString", format!("(){STRING}"), &[])
                .and_then(|message| message.l())
                .ok()?;
            read_string(env, &message).ok().flatten()
        });
    // `toString` can throw too.
    let _ = env.exception_clear();
    Some(Error::Platform(
        message.unwrap_or_else(|| "a Java call threw".to_owned()),
    ))
}

/// A Java string, or null.
fn build_optional_string<'local>(
    env: &mut JNIEnv<'local>,
    text: Option<&str>,
) -> Result<JObject<'local>> {
    Ok(match text {
        Some(text) => env.new_string(text)?.into(),
        None => JObject::null(),
    })
}

fn read_string(env: &mut JNIEnv<'_>, string: &JObject<'_>) -> Result<Option<String>> {
    if string.is_null() {
        return Ok(None);
    }
    // SAFETY: our Java code only ever hands strings to these reads.
    let string = unsafe { env.get_string_unchecked(<&JString>::from(string)) }?;
    Ok(Some(string.into()))
}

/// A Java `String[]` our Java code built, with nulls as empty strings.
fn read_strings(env: &mut JNIEnv<'_>, array: &JObject<'_>) -> Result<Vec<String>> {
    if array.is_null() {
        return Ok(Vec::new());
    }
    let array = <&JObjectArray>::from(array);
    let length = env.get_array_length(array)?;
    let mut strings = Vec::with_capacity(usize::try_from(length).unwrap_or_default());
    for index in 0..length {
        let element = env.get_object_array_element(array, index)?;
        strings.push(read_string(env, &element)?.unwrap_or_default());
        env.delete_local_ref(element)?;
    }
    Ok(strings)
}

fn read_string_field(
    env: &mut JNIEnv<'_>,
    object: &JObject<'_>,
    name: &str,
) -> Result<Option<String>> {
    let value = env.get_field(object, name, STRING)?.l()?;
    read_string(env, &value)
}

fn read_bytes_field(
    env: &mut JNIEnv<'_>,
    object: &JObject<'_>,
    name: &str,
) -> Result<Option<Vec<u8>>> {
    let value = env.get_field(object, name, "[B")?.l()?;
    if value.is_null() {
        return Ok(None);
    }
    Ok(Some(env.convert_byte_array(JByteArray::from(value))?))
}
