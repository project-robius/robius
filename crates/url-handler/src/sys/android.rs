//! Android: a URL that opens the app comes as an `ACTION_VIEW` intent to the activity whose
//! intent filter takes it, both when it starts the app and while the app runs. With Makepad, the
//! app's activity hands each such intent to us; other toolkits hand none over, so there we only
//! get the URL that the activity was started with.

use jni::{
    objects::{JObject, JString, JValue},
    JNIEnv,
};
use robius_android_env::RawIntent;

use crate::{catch_panic, delivery, AppUrls, Error, Launch, OpenedUrl, Result};

const ACTION_VIEW: &str = "android.intent.action.VIEW";
/// `PackageManager.MATCH_DEFAULT_ONLY`: only activities that take implicit intents, as a browser
/// or another app sends them.
const MATCH_DEFAULT_ONLY: i32 = 0x0001_0000;

pub(crate) fn register(_: &AppUrls) -> Result<Launch> {
    if robius_android_env::get_toolkit_components().is_some() {
        if !robius_android_env::register_intent_handler(ACTION_VIEW, take) {
            return Err(Error::Platform(
                "something else already takes the app's VIEW intents".to_owned(),
            ));
        }
        return Ok(Launch::Normal);
    }
    // Only the intent that started the activity, if it was a URL's.
    let url = robius_android_env::with_activity(|env, activity| {
        in_local_frame(env, |env| {
            let intent = env
                .call_method(activity, "getIntent", "()Landroid/content/Intent;", &[])?
                .l()?;
            get_view_url(env, &intent)
        })
    });
    match url {
        Ok(Ok(Some(url))) => delivery::deliver(OpenedUrl::new(url)),
        Ok(Ok(None)) => {}
        Ok(Err(error)) | Err(error) => {
            log_warn!("couldn't read the URL that started the app: {error}");
        }
    }
    Ok(Launch::Normal)
}

/// Hands the app the URL of a VIEW intent, on the main thread.
fn take(raw: RawIntent) {
    let url = catch_panic(|| {
        // SAFETY: the toolkit's pointers are valid during this call.
        let mut env = unsafe { JNIEnv::from_raw(raw.env) }.ok()?;
        let intent = unsafe { JObject::from_raw(raw.intent) };
        in_local_frame(&mut env, |env| get_view_url(env, &intent)).ok()?
    });
    match url {
        Some(Some(url)) => delivery::deliver(OpenedUrl::new(url)),
        Some(None) => log_warn!("a VIEW intent came without a URL"),
        None => log_error!("couldn't read the URL of a VIEW intent"),
    }
}

/// The URL of `intent` if it's a VIEW intent.
fn get_view_url(env: &mut JNIEnv<'_>, intent: &JObject<'_>) -> jni::errors::Result<Option<String>> {
    if intent.is_null() {
        return Ok(None);
    }
    let action = env
        .call_method(intent, "getAction", "()Ljava/lang/String;", &[])?
        .l()?;
    if action.is_null() || String::from(env.get_string(&JString::from(action))?) != ACTION_VIEW {
        return Ok(None);
    }
    let url = env
        .call_method(intent, "getDataString", "()Ljava/lang/String;", &[])?
        .l()?;
    if url.is_null() {
        return Ok(None);
    }
    Ok(Some(env.get_string(&JString::from(url))?.into()))
}

pub(crate) fn opens_this_app(scheme: &str) -> Result<bool> {
    let opens = robius_android_env::with_application_context(|env, context| {
        in_local_frame(env, |env| is_resolved_to_this_app(env, context, scheme))
    });
    match opens {
        Ok(Ok(opens)) => Ok(opens),
        Ok(Err(error)) | Err(error) => Err(Error::Platform(format!(
            "couldn't ask Android which app opens {scheme} URLs: {error}"
        ))),
    }
}

/// Whether Android sends a VIEW intent for a `scheme:` URL to this app, or lets the user pick
/// among apps that include this one.
fn is_resolved_to_this_app(
    env: &mut JNIEnv<'_>,
    context: &JObject<'_>,
    scheme: &str,
) -> jni::errors::Result<bool> {
    let package_name = env
        .call_method(context, "getPackageName", "()Ljava/lang/String;", &[])?
        .l()?;
    let package_name: String = env.get_string(&JString::from(package_name))?.into();
    let url = env.new_string(format!("{scheme}:"))?;
    let uri = env
        .call_static_method(
            "android/net/Uri",
            "parse",
            "(Ljava/lang/String;)Landroid/net/Uri;",
            &[JValue::Object(&url)],
        )?
        .l()?;
    let action = env.new_string(ACTION_VIEW)?;
    let intent = env.new_object(
        "android/content/Intent",
        "(Ljava/lang/String;Landroid/net/Uri;)V",
        &[JValue::Object(&action), JValue::Object(&uri)],
    )?;
    let package_manager = env
        .call_method(
            context,
            "getPackageManager",
            "()Landroid/content/pm/PackageManager;",
            &[],
        )?
        .l()?;
    let resolved = env
        .call_method(
            &package_manager,
            "resolveActivity",
            "(Landroid/content/Intent;I)Landroid/content/pm/ResolveInfo;",
            &[JValue::Object(&intent), JValue::Int(MATCH_DEFAULT_ONLY)],
        )?
        .l()?;
    if resolved.is_null() {
        return Ok(false);
    }
    let resolved_package = get_activity_package(env, &resolved)?;
    if resolved_package == package_name {
        return Ok(true);
    }
    // With several apps and no default, Android resolves to its chooser, which offers this app if
    // it's among the matches.
    if resolved_package != "android" {
        return Ok(false);
    }
    let matches = env
        .call_method(
            &package_manager,
            "queryIntentActivities",
            "(Landroid/content/Intent;I)Ljava/util/List;",
            &[JValue::Object(&intent), JValue::Int(MATCH_DEFAULT_ONLY)],
        )?
        .l()?;
    let count = env.call_method(&matches, "size", "()I", &[])?.i()?;
    for index in 0..count {
        let info = env
            .call_method(
                &matches,
                "get",
                "(I)Ljava/lang/Object;",
                &[JValue::Int(index)],
            )?
            .l()?;
        if get_activity_package(env, &info)? == package_name {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The package of a `ResolveInfo`'s activity.
fn get_activity_package(env: &mut JNIEnv<'_>, info: &JObject<'_>) -> jni::errors::Result<String> {
    let activity = env
        .get_field(info, "activityInfo", "Landroid/content/pm/ActivityInfo;")?
        .l()?;
    if activity.is_null() {
        return Ok(String::new());
    }
    let package = env
        .get_field(&activity, "packageName", "Ljava/lang/String;")?
        .l()?;
    if package.is_null() {
        return Ok(String::new());
    }
    Ok(env.get_string(&JString::from(package))?.into())
}

/// Runs `f` in a local frame, so a thread that stays attached doesn't keep its references, and
/// clears any exception it left, so this thread's next JNI call still works.
fn in_local_frame<T>(
    env: &mut JNIEnv<'_>,
    f: impl FnOnce(&mut JNIEnv<'_>) -> jni::errors::Result<T>,
) -> jni::errors::Result<T> {
    let result = env.with_local_frame(16, |env| f(env));
    if matches!(env.exception_check(), Ok(true)) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
    result
}

/// Android keeps a single instance itself.
pub(crate) fn on_app_exit() {}
