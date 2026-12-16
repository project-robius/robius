//! The crate's Java classes, loaded from the dex `build.rs` compiles, and the natives they call.

use std::{
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        Mutex, OnceLock,
    },
};

use jni::{
    objects::{GlobalRef, JClass, JObject, JValue},
    sys::{jboolean, jlong},
    JNIEnv, NativeMethod,
};

use super::{
    build_optional_string,
    completion::{CompletionInner, Hold},
    intent, read_string, run_after_os_effects, take_exception, ShowCallback,
};
use crate::{callback::Callback, dispatch, lock, schedule, show, Error, Result};

/// Every `.java` file in `src/sys/android/java`, compiled by `build.rs`.
const DEX: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/classes.dex"));

static NOTIFICATIONS: OnceLock<GlobalRef> = OnceLock::new();
static LOADING: Mutex<()> = Mutex::new(());
static STATUS_ICON: OnceLock<&'static [u8]> = OnceLock::new();
static HAS_GIVEN_STATUS_ICON: AtomicBool = AtomicBool::new(false);

pub(super) fn set_status_icon(png: &'static [u8]) {
    let _ = STATUS_ICON.set(png);
}

/// `Notifications`, loaded and set up by the first call that needs it, which also hands Java the
/// status icon once there is one.
pub(super) fn get_notifications_class(
    env: &mut JNIEnv<'_>,
    context: &JObject<'_>,
) -> Result<&'static GlobalRef> {
    if let Some(class) = NOTIFICATIONS.get() {
        if STATUS_ICON.get().is_none() || HAS_GIVEN_STATUS_ICON.load(SeqCst) {
            return Ok(class);
        }
    }
    let _loading = lock(&LOADING);
    let class = match NOTIFICATIONS.get() {
        Some(class) => class,
        None => {
            let class = load(env, context)?;
            NOTIFICATIONS.get_or_init(|| class)
        }
    };
    if let Some(png) = STATUS_ICON.get() {
        if !HAS_GIVEN_STATUS_ICON.swap(true, SeqCst) {
            let given = env.byte_array_from_slice(png).and_then(|png| {
                env.call_static_method(class, "setStatusIcon", "([B)V", &[JValue::Object(&png)])
            });
            // The call that brought us here can still go ahead, with the fallback icon.
            if let Err(error) = given {
                let error = take_exception(env).unwrap_or_else(|| error.into());
                log_error!("couldn't hand Android the status icon: {error}");
            }
        }
    }
    Ok(class)
}

/// Loads the dex, registers the natives, and runs Java's one-time setup.
fn load(env: &mut JNIEnv<'_>, context: &JObject<'_>) -> Result<GlobalRef> {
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
    let name = env.new_string("robius.notifications.Notifications")?;
    let class = JClass::from(
        env.call_method(
            &loader,
            "loadClass",
            "(Ljava/lang/String;)Ljava/lang/Class;",
            &[JValue::Object(&name)],
        )?
        .l()?,
    );
    // These must be kept in sync with the natives `Notifications.java` declares.
    env.register_native_methods(
        &class,
        &[
            build_native_method(
                "rustPermissionCallback",
                "(JZ)V",
                rust_permission_callback as *mut c_void,
            ),
            build_native_method(
                "rustShowCallback",
                "(JLjava/lang/String;)V",
                rust_show_callback as *mut c_void,
            ),
            build_native_method(
                "rustScheduleWake",
                "(Ljava/lang/Object;)V",
                rust_schedule_wake as *mut c_void,
            ),
            build_native_method("rustRunCallback", "(J)V", rust_run_callback as *mut c_void),
            build_native_method(
                "rustDeliverIntent",
                "(Landroid/content/Intent;Ljava/lang/Object;)V",
                rust_deliver_intent as *mut c_void,
            ),
        ],
    )?;
    let components = robius_android_env::get_toolkit_components();
    let receiver = build_optional_string(env, components.map(|components| components.receiver))?;
    let activity = build_optional_string(env, components.map(|components| components.activity))?;
    let job_service =
        build_optional_string(env, components.map(|components| components.job_service))?;
    env.call_static_method(
        &class,
        "init",
        "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
        &[
            JValue::Object(context),
            JValue::Object(&receiver),
            JValue::Object(&activity),
            JValue::Object(&job_service),
        ],
    )?;
    Ok(env.new_global_ref(class)?)
}

fn build_native_method(name: &str, signature: &str, fn_ptr: *mut c_void) -> NativeMethod {
    NativeMethod {
        name: name.into(),
        sig: signature.into(),
        fn_ptr,
    }
}

/// Hands a Rust closure to Java as a `long`, which Java gives back exactly once.
pub(super) fn into_java_callback(callback: Box<dyn FnOnce() + Send>) -> jlong {
    Box::into_raw(Box::new(callback)) as usize as jlong
}

/// Takes back a closure `into_java_callback` handed to Java. `callback` must come from there,
/// and be taken back only once.
pub(super) unsafe fn take_java_callback(callback: jlong) -> Box<dyn FnOnce() + Send> {
    *Box::from_raw(callback as usize as *mut Box<dyn FnOnce() + Send>)
}

extern "system" fn rust_permission_callback(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    callback: jlong,
    is_granted: jboolean,
) {
    // Unwinding into Java would abort the process.
    let _ = catch_unwind(|| {
        // SAFETY: `request_permission` made it with `Box::into_raw`, and Java delivers it once.
        let callback = unsafe { Box::from_raw(callback as usize as *mut Callback<bool>) };
        callback.send(Ok(is_granted != 0));
    });
    clear_exception(&mut env);
}

/// A show's post went out, or needed nothing posted, with a null `error`, or failed with it.
extern "system" fn rust_show_callback(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    callback: jlong,
    error: JObject<'_>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `show_then` made it with `Box::into_raw`, and Java answers each one once.
        let callback = *unsafe { Box::from_raw(callback as usize as *mut ShowCallback) };
        let result = match read_string(&mut env, &error) {
            Ok(None) => Ok(()),
            Ok(Some(error)) => Err(Error::Platform(error)),
            Err(error) => Err(error),
        };
        // It never showed, so like a closed one it has no bar left to move.
        if result.is_err() && callback.progress_generation != 0 {
            show::remove_closed_progress(&callback.id, callback.progress_generation);
        }
        if let Some(on_shown) = callback.on_shown {
            on_shown.send(result);
        }
    }));
    clear_exception(&mut env);
}

/// The alarm went off. Its broadcast goes on until the due notifications reach Android, or for at
/// most 8 s, since the device can sleep again once it ends.
extern "system" fn rust_schedule_wake(mut env: JNIEnv<'_>, _: JClass<'_>, hold: JObject<'_>) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        schedule::wake();
        match env.new_global_ref(&hold) {
            Ok(hold) => {
                let hold = CompletionInner::new(Hold::Broadcast(hold));
                dispatch::submit(move || run_after_os_effects(Box::new(move || drop(hold))));
            }
            // Java's own deadline still finishes the broadcast.
            Err(error) => log_error!("couldn't keep the notification alarm's broadcast: {error}"),
        }
    }));
    clear_exception(&mut env);
}

extern "system" fn rust_run_callback(mut env: JNIEnv<'_>, _: JClass<'_>, callback: jlong) {
    let _ = catch_unwind(|| {
        // SAFETY: Java hands each callback back exactly once.
        let callback = unsafe { take_java_callback(callback) };
        callback();
    });
    clear_exception(&mut env);
}

extern "system" fn rust_deliver_intent(
    mut env: JNIEnv<'_>,
    class: JClass<'_>,
    intent: JObject<'_>,
    hold: JObject<'_>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        intent::receive_from_java(&mut env, &class, &intent, &hold);
    }));
    clear_exception(&mut env);
}

/// Our natives return to Java with nothing pending, so a failure here can't throw there.
fn clear_exception(env: &mut JNIEnv<'_>) {
    if let Some(error) = take_exception(env) {
        log_warn!("a notification callback left a Java exception behind: {error}");
    }
}
