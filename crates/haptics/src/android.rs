//! Android plays haptic feedback through `View.performHapticFeedback`, on the current activity's window,
//! which needs no permission and follows the user's touch feedback setting. It needs no preparation.
//!
//! Each type of feedback plays one of the `HapticFeedbackConstants`, or nothing if Android has none for it,
//! e.g., for hovering. Newer versions of Android added better ones for some types, so we use the best one
//! that this device's version of Android has.
//!
//! `performHapticFeedback` takes no intensity. So since Android 11 (API level 30), feedback below its full
//! intensity plays through the app's `Vibrator` instead, as a composition of the vibrator's primitives that
//! plays like Android's haptic for that constant, with each primitive's scale multiplied by the intensity.
//! It plays as touch feedback, so the user's settings for that still apply. This needs the
//! `android.permission.VIBRATE` permission and a vibrator that has those primitives: without either,
//! the feedback plays at its full intensity. So does a text handle's move, which only some devices play.
//!
//! Vibrations play through the `Vibrator` service, for which the app must declare the
//! `android.permission.VIBRATE` permission. Since Android 8.0 (API level 26), each step of a pattern plays
//! at its own amplitude, but a motor without amplitude control (see `Vibrator.hasAmplitudeControl()`) plays
//! every step that isn't a pause at its default strength, as every motor does before Android 8.0.
//! Each step lasts a whole number of milliseconds. A pattern can last at most about 25 days and have
//! at most 700 steps, counting adjacent steps of the same intensity as one: for a longer one,
//! `vibrate` returns `Error::Unsupported`.
//!
//! `stop` only stops what the app's `Vibrator` plays: the system plays the feedback of `performHapticFeedback`
//! itself, and it's over within a fraction of a second anyway. The `Vibrator` needs no activity, unlike
//! `performHapticFeedback`, which plays on the activity's window. Any thread can call these functions.
//! But since Android 10 (API level 29), Android drops the vibrations of an app that isn't in the foreground
//! and runs no foreground service, and `vibrate` still returns `Ok`.
//!
//! This works on every version of Android that Rust builds for: Android 4.4 (API level 19) and later,
//! or since Rust 1.82, Android 5.0 (API level 21) and later.

use std::sync::OnceLock;

use jni::{
    objects::{JIntArray, JLongArray, JObject, JValue},
    JNIEnv,
};

use crate::{Error, Feedback, Result, VibrationStep};

type JniResult<T> = jni::errors::Result<T>;

/// The longest that a pattern can last, in milliseconds. Since Android 12 (API level 31), each step's duration
/// is an `int`, and the vibrator's HAL takes how long to stay on as one too.
const MAX_MILLIS: u128 = i32::MAX as u128;

/// The most steps that a pattern can have. Android sends it to its vibrator service in one binder call,
/// and only logs it if that fails. Since Android 12, each step takes about 90 bytes there, so this keeps
/// the call under the 64 KB that `IBinder.getSuggestedMaxIpcSizeBytes()` suggests.
const MAX_STEPS: usize = 700;

pub(crate) fn perform(feedback: Feedback, intensity: Option<f64>) -> Result<()> {
    let names = constant_names(feedback);
    if names.is_empty() {
        return Ok(());
    }
    if let Some(intensity) = intensity.filter(|&intensity| intensity < 1.0) {
        let scaled =
            with_context(Context::Application, |env, application| perform_scaled(env, application, names, intensity));
        // Where it can't play weaker, it plays at its full intensity.
        if let Ok(true) = scaled {
            return Ok(());
        }
    }
    with_context(Context::Activity, |env, activity| {
        let Some(constant) = constant(env, names)? else {
            return Ok(Ok(()));
        };
        // An ndk-context host can set the application as its context, which has no window.
        if !env.is_instance_of(activity, "android/app/Activity")? {
            return Ok(Err(Error::Unavailable("the app's Android context isn't an activity".into())));
        }
        let window = env.call_method(activity, "getWindow", "()Landroid/view/Window;", &[])?.l()?;
        if window.is_null() {
            return Ok(Err(Error::Unavailable("the activity has no window".into())));
        }
        // Unlike `getDecorView`, this never makes the window's views, so any thread can call it.
        let view = env.call_method(&window, "peekDecorView", "()Landroid/view/View;", &[])?.l()?;
        if view.is_null() {
            return Ok(Err(Error::Unavailable("the activity isn't shown yet".into())));
        }
        // This only asks the system to play the feedback, so unlike most of a view's methods,
        // any thread can call it. Before Android 13, it returns `false` if the user turned off touch feedback.
        env.call_method(&view, "performHapticFeedback", "(I)Z", &[JValue::Int(constant)])?.z()?;
        Ok(Ok(()))
    })?
}

pub(crate) fn prepare(_feedback: Feedback) {}

pub(crate) fn vibrate(pattern: &[VibrationStep]) -> Result<()> {
    let waveform = Waveform::new(pattern)?;
    with_context(Context::Application, |env, application| {
        let api_level = api_level(env)?;
        let Some(vibrator) = vibrator(env, application, api_level)? else {
            return Ok(Err(Error::Unsupported));
        };
        if !env.call_method(&vibrator, "hasVibrator", "()Z", &[])?.z()? {
            return Ok(Err(Error::Unsupported));
        }
        if !has_vibrate_permission(env, application)? {
            return Ok(Err(Error::PermissionDenied));
        }
        // In both calls, -1 plays the pattern once, without repeating any of it.
        if api_level < 26 {
            let timings = long_array(env, &waveform.on_off_timings())?;
            let args = [JValue::Object(&timings), JValue::Int(-1)];
            return call_vibrator(env, &vibrator, "vibrate", "([JI)V", &args);
        }
        let timings = long_array(env, &waveform.timings)?;
        let amplitudes = int_array(env, &waveform.amplitudes)?;
        let args = [JValue::Object(&timings), JValue::Object(&amplitudes), JValue::Int(-1)];
        let signature = "([J[II)Landroid/os/VibrationEffect;";
        let effect = env.call_static_method("android/os/VibrationEffect", "createWaveform", signature, &args)?.l()?;
        // Without attributes, Android treats a short pattern as touch feedback and a longer one as any other
        // vibration, so each follows the user's setting for its kind. Chrome's `navigator.vibrate` and
        // React Native's `Vibration` don't pass any either.
        call_vibrator(env, &vibrator, "vibrate", "(Landroid/os/VibrationEffect;)V", &[JValue::Object(&effect)])
    })?
}

pub(crate) fn stop() -> Result<()> {
    with_context(Context::Application, |env, application| {
        // Without the permission, we can't have vibrated, and `cancel()` would throw.
        if !has_vibrate_permission(env, application)? {
            return Ok(Ok(()));
        }
        let api_level = api_level(env)?;
        match vibrator(env, application, api_level)? {
            Some(vibrator) => call_vibrator(env, &vibrator, "cancel", "()V", &[]),
            None => Ok(Ok(())),
        }
    })?
}

pub(crate) fn is_supported() -> bool {
    with_context(Context::Application, |env, application| {
        let api_level = api_level(env)?;
        match vibrator(env, application, api_level)? {
            Some(vibrator) => env.call_method(&vibrator, "hasVibrator", "()Z", &[])?.z(),
            None => Ok(false),
        }
    })
    .unwrap_or(false)
}

/// Android has its own haptic for every type of feedback that its apps play one for, so it plays no patterns.
pub(crate) fn set_pattern(_feedback: Feedback, _pattern: &[VibrationStep]) -> Result<()> {
    Ok(())
}

pub(crate) fn reset_pattern(_feedback: Feedback) {}

/// The names of the `HapticFeedbackConstants` that play each type of feedback, best first.
///
/// The next one is what AndroidX's `HapticFeedbackConstantsCompat` plays instead on versions of Android
/// that lack the one before it. Where even `CONTEXT_CLICK` and `CLOCK_TICK` are missing, before Android 6.0
/// and 5.0, AndroidX plays nothing, but we play `KEYBOARD_TAP`: by default, those versions play it as one
/// short buzz, closer to a tick than the others' two. A device that has none of them plays nothing,
/// as AndroidX does then.
fn constant_names(feedback: Feedback) -> &'static [&'static str] {
    match feedback {
        // Android 11 (API level 30) added these, and Android has nothing for a warning.
        Feedback::Success => &["CONFIRM", "VIRTUAL_KEY"],
        Feedback::Warning | Feedback::Error => &["REJECT", "LONG_PRESS"],

        // Android has no impacts, so these go by weight: since Android 9, `CONTEXT_CLICK` plays a tick,
        // `KEYBOARD_TAP` a click, and `LONG_PRESS` a heavy click. (Flutter plays `CONTEXT_CLICK` for a heavy
        // impact, which makes it lighter than its light one.)
        Feedback::LightImpact => &["CONTEXT_CLICK", "KEYBOARD_TAP"],
        Feedback::MediumImpact => &["KEYBOARD_TAP"],
        Feedback::HeavyImpact => &["LONG_PRESS"],
        // `CLOCK_TICK`'s texture tick would feel softer, but it's meant for textures: since Android 10, a vibrator
        // without a tick effect plays nothing for it, and before Android 8.1 it plays 125 ms late by default.
        // So a soft impact plays the light one's tick, and a rigid one a plain click.
        Feedback::SoftImpact => &["CONTEXT_CLICK", "KEYBOARD_TAP"],
        Feedback::RigidImpact => &["VIRTUAL_KEY"],

        // Android 14 (API level 34) added the first one of each of these.
        Feedback::Selection => &["SEGMENT_TICK", "CONTEXT_CLICK", "KEYBOARD_TAP"],
        // Android has nothing for snapping into alignment or a change in pressure,
        // so these play the selection's tick for moving between discrete values.
        Feedback::Alignment | Feedback::LevelChange => &["SEGMENT_TICK", "CONTEXT_CLICK", "KEYBOARD_TAP"],
        Feedback::SegmentFrequentTick => &["SEGMENT_FREQUENT_TICK", "CLOCK_TICK", "KEYBOARD_TAP"],
        Feedback::ToggleOn => &["TOGGLE_ON", "CONTEXT_CLICK", "KEYBOARD_TAP"],
        Feedback::ToggleOff => &["TOGGLE_OFF", "CLOCK_TICK", "KEYBOARD_TAP"],
        Feedback::GestureThresholdActivate => &["GESTURE_THRESHOLD_ACTIVATE", "CONTEXT_CLICK", "KEYBOARD_TAP"],
        Feedback::GestureThresholdDeactivate => &["GESTURE_THRESHOLD_DEACTIVATE", "CLOCK_TICK", "KEYBOARD_TAP"],
        Feedback::DragStart => &["DRAG_START", "LONG_PRESS"],

        // Android 11 (API level 30) added the first one of each of these.
        Feedback::GestureStart => &["GESTURE_START", "VIRTUAL_KEY"],
        Feedback::GestureEnd => &["GESTURE_END", "CONTEXT_CLICK", "KEYBOARD_TAP"],

        // Android 8.1 (API level 27) added these, and AndroidX plays nothing for them before.
        Feedback::VirtualKeyRelease => &["VIRTUAL_KEY_RELEASE"],
        Feedback::KeyboardRelease => &["KEYBOARD_RELEASE"],
        Feedback::TextHandleMove => &["TEXT_HANDLE_MOVE"],

        Feedback::VirtualKey => &["VIRTUAL_KEY"],
        // Android 8.1 added `KEYBOARD_PRESS` as another name for it.
        Feedback::KeyboardPress => &["KEYBOARD_TAP"],
        Feedback::ContextClick => &["CONTEXT_CLICK", "KEYBOARD_TAP"],
        Feedback::LongPress => &["LONG_PRESS"],

        // Android plays nothing when a pointer moves onto something.
        Feedback::Hover => &[],
    }
}

/// Returns the value of the first of the given `HapticFeedbackConstants` that this device has, if any.
fn constant(env: &mut JNIEnv<'_>, names: &[&str]) -> JniResult<Option<i32>> {
    let api_level = api_level(env)?;
    for name in names.iter().filter(|name| added_in(name) <= api_level) {
        match env.get_static_field("android/view/HapticFeedbackConstants", *name, "I") {
            Ok(value) => return value.i().map(Some),
            // A device whose version of Android lacks it anyway.
            Err(jni::errors::Error::JavaException) => env.exception_clear()?,
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// The API level that made a `HapticFeedbackConstants` public.
///
/// Like AndroidX, we check it before using one: Android 9 and 10 already have some of them, but hidden,
/// and an app that touches a hidden one gets a warning in its log.
fn added_in(name: &str) -> i32 {
    match name {
        "SEGMENT_TICK"
        | "SEGMENT_FREQUENT_TICK"
        | "TOGGLE_ON"
        | "TOGGLE_OFF"
        | "GESTURE_THRESHOLD_ACTIVATE"
        | "GESTURE_THRESHOLD_DEACTIVATE"
        | "DRAG_START" => 34,
        "CONFIRM" | "REJECT" | "GESTURE_START" | "GESTURE_END" => 30,
        "VIRTUAL_KEY_RELEASE" | "KEYBOARD_RELEASE" | "TEXT_HANDLE_MOVE" => 27,
        "CONTEXT_CLICK" => 23,
        "CLOCK_TICK" => 21,
        // Every version that Rust builds for (API level 19 and later) has the others.
        _ => 0,
    }
}

/// One of `VibrationEffect.Composition`'s primitives, at a scale, after a pause of `delay` milliseconds.
struct Primitive {
    id: i32,
    scale: f32,
    delay: i32,
}

// The primitives that we play. Android 11 (API level 30) added the click and the tick,
// and Android 12 (API level 31) the low tick.
const PRIMITIVE_CLICK: i32 = 1;
const PRIMITIVE_TICK: i32 = 7;
const PRIMITIVE_LOW_TICK: i32 = 8;

// Android's predefined effects, as the primitives that play like them. Pixels set the default touch feedback intensity
// to high, at which Android plays a predefined effect at strong strength and a primitive at its own scale.
// Pixels' vibrator HAL, as AOSP had it until Android 15 QPR2, then plays a click as the click primitive at 0.7,
// a heavy click at 1.0, a double click as a click and then a heavy click 100 ms later, a tick as the click primitive
// at 0.5, and a texture tick as the tick primitive at 0.5.
const EFFECT_CLICK: &[Primitive] = &[Primitive { id: PRIMITIVE_CLICK, scale: 0.7, delay: 0 }];
const EFFECT_HEAVY_CLICK: &[Primitive] = &[Primitive { id: PRIMITIVE_CLICK, scale: 1.0, delay: 0 }];
const EFFECT_DOUBLE_CLICK: &[Primitive] = &[
    Primitive { id: PRIMITIVE_CLICK, scale: 0.7, delay: 0 },
    Primitive { id: PRIMITIVE_CLICK, scale: 1.0, delay: 100 },
];
const EFFECT_TICK: &[Primitive] = &[Primitive { id: PRIMITIVE_CLICK, scale: 0.5, delay: 0 }];
const EFFECT_TEXTURE_TICK: &[Primitive] = &[Primitive { id: PRIMITIVE_TICK, scale: 0.5, delay: 0 }];

/// What Android plays for each of the `HapticFeedbackConstants` that we use, as compositions, best first.
///
/// Only some devices play `TEXT_HANDLE_MOVE`, which apps can't tell, so it always plays as itself.
fn compositions(name: &str) -> &'static [&'static [Primitive]] {
    match name {
        "CONFIRM" | "GESTURE_START" | "KEYBOARD_TAP" | "VIRTUAL_KEY" => &[EFFECT_CLICK],
        "DRAG_START" | "LONG_PRESS" => &[EFFECT_HEAVY_CLICK],
        "REJECT" => &[EFFECT_DOUBLE_CLICK],
        "CONTEXT_CLICK"
        | "GESTURE_END"
        | "GESTURE_THRESHOLD_ACTIVATE"
        | "KEYBOARD_RELEASE"
        | "SEGMENT_TICK"
        | "VIRTUAL_KEY_RELEASE" => &[EFFECT_TICK],
        "CLOCK_TICK" | "SEGMENT_FREQUENT_TICK" => &[EFFECT_TEXTURE_TICK],
        // Android 14 (API level 34) plays these primitives itself, where the vibrator has them,
        // and otherwise a tick or a texture tick.
        "TOGGLE_ON" => &[&[Primitive { id: PRIMITIVE_TICK, scale: 0.5, delay: 0 }], EFFECT_TICK],
        "TOGGLE_OFF" => &[&[Primitive { id: PRIMITIVE_LOW_TICK, scale: 0.2, delay: 0 }], EFFECT_TEXTURE_TICK],
        "GESTURE_THRESHOLD_DEACTIVATE" => &[&[Primitive { id: PRIMITIVE_TICK, scale: 0.4, delay: 0 }]],
        _ => &[],
    }
}

/// Plays the first of the given `HapticFeedbackConstants` that this device has, through the app's `Vibrator`,
/// as a composition scaled by `intensity`. Returns whether it could.
fn perform_scaled(env: &mut JNIEnv<'_>, application: &JObject<'_>, names: &[&str], intensity: f64) -> JniResult<bool> {
    let api_level = api_level(env)?;
    let Some(name) = names.iter().find(|name| added_in(name) <= api_level) else {
        return Ok(false);
    };
    // Android 11 (API level 30) added compositions.
    if api_level < 30 || compositions(name).is_empty() || !has_vibrate_permission(env, application)? {
        return Ok(false);
    }
    // Since Android 13 (API level 33), the vibrator service applies this setting to all touch feedback,
    // and asks apps to leave it to the service. Before, only `performHapticFeedback` checks it.
    if api_level < 33 && !touch_feedback_enabled(env, application)? {
        return Ok(false);
    }
    let Some(vibrator) = vibrator(env, application, api_level)? else {
        return Ok(false);
    };
    let supported = supported_primitives(env, &vibrator, api_level)?;
    let Some(composition) = compositions(name)
        .iter()
        .find(|composition| composition.iter().all(|primitive| supported & (1 << primitive.id) != 0))
    else {
        return Ok(false);
    };
    let effect = compose(env, composition, intensity)?;
    let (attributes, signature) = if api_level >= 33 {
        // 18 is `VibrationAttributes.USAGE_TOUCH`.
        let signature = "(I)Landroid/os/VibrationAttributes;";
        let attributes =
            env.call_static_method("android/os/VibrationAttributes", "createForUsage", signature, &[JValue::Int(18)])?;
        (attributes.l()?, "(Landroid/os/VibrationEffect;Landroid/os/VibrationAttributes;)V")
    } else {
        // Until then, `vibrate` only takes `AudioAttributes`, with this usage for touch feedback,
        // as Android's own touch feedback does. 13 is `AudioAttributes.USAGE_ASSISTANCE_SONIFICATION`.
        let builder = env.new_object("android/media/AudioAttributes$Builder", "()V", &[])?;
        let signature = "(I)Landroid/media/AudioAttributes$Builder;";
        let builder = env.call_method(&builder, "setUsage", signature, &[JValue::Int(13)])?.l()?;
        let attributes = env.call_method(&builder, "build", "()Landroid/media/AudioAttributes;", &[])?.l()?;
        (attributes, "(Landroid/os/VibrationEffect;Landroid/media/AudioAttributes;)V")
    };
    env.call_method(&vibrator, "vibrate", signature, &[JValue::Object(&effect), JValue::Object(&attributes)])?;
    Ok(true)
}

/// Makes a `VibrationEffect` that plays the given primitives, with their scales multiplied by `intensity`.
fn compose<'local>(env: &mut JNIEnv<'local>, primitives: &[Primitive], intensity: f64) -> JniResult<JObject<'local>> {
    let signature = "()Landroid/os/VibrationEffect$Composition;";
    let mut composition =
        env.call_static_method("android/os/VibrationEffect", "startComposition", signature, &[])?.l()?;
    for primitive in primitives {
        let scale = (f64::from(primitive.scale) * intensity) as f32;
        let args = [JValue::Int(primitive.id), JValue::Float(scale), JValue::Int(primitive.delay)];
        let signature = "(IFI)Landroid/os/VibrationEffect$Composition;";
        composition = env.call_method(&composition, "addPrimitive", signature, &args)?.l()?;
    }
    env.call_method(&composition, "compose", "()Landroid/os/VibrationEffect;", &[])?.l()
}

/// Returns the primitives that the vibrator has, as a bit for each ID.
///
/// They can't change, so we only ask once. Android 11 doesn't know which ones a vibrator has,
/// so it says that one that plays compositions has them all.
fn supported_primitives(env: &mut JNIEnv<'_>, vibrator: &JObject<'_>, api_level: i32) -> JniResult<u32> {
    static SUPPORTED: OnceLock<u32> = OnceLock::new();
    if let Some(&supported) = SUPPORTED.get() {
        return Ok(supported);
    }
    let ids: &[i32] = if api_level >= 31 {
        &[PRIMITIVE_CLICK, PRIMITIVE_TICK, PRIMITIVE_LOW_TICK]
    } else {
        &[PRIMITIVE_CLICK, PRIMITIVE_TICK]
    };
    let mut supported = 0;
    for &id in ids {
        let array = int_array(env, &[id])?;
        if env.call_method(vibrator, "areAllPrimitivesSupported", "([I)Z", &[JValue::Object(&array)])?.z()? {
            supported |= 1 << id;
        }
    }
    Ok(*SUPPORTED.get_or_init(|| supported))
}

/// Returns whether the user left touch feedback on.
fn touch_feedback_enabled(env: &mut JNIEnv<'_>, context: &JObject<'_>) -> JniResult<bool> {
    let resolver = env.call_method(context, "getContentResolver", "()Landroid/content/ContentResolver;", &[])?.l()?;
    // `Settings.System.HAPTIC_FEEDBACK_ENABLED`. Like Android, we take it as off if it's missing.
    let name = env.new_string("haptic_feedback_enabled")?;
    let args = [JValue::Object(&resolver), JValue::Object(&name), JValue::Int(0)];
    let signature = "(Landroid/content/ContentResolver;Ljava/lang/String;I)I";
    Ok(env.call_static_method("android/provider/Settings$System", "getInt", signature, &args)?.i()? != 0)
}

/// A vibration pattern as Android plays it.
struct Waveform {
    /// How long each step lasts, in milliseconds.
    timings: Vec<i64>,
    /// How strongly each step vibrates, from 1 to 255, or 0 for a pause.
    amplitudes: Vec<i32>,
}

impl Waveform {
    fn new(pattern: &[VibrationStep]) -> Result<Self> {
        // Adjacent steps of the same amplitude play as one, so we merge them, which also keeps us from
        // rounding them to milliseconds one by one.
        let mut steps: Vec<(u128, i32)> = Vec::new();
        for step in pattern {
            let (nanos, amplitude) = (step.duration.as_nanos(), amplitude(step.intensity));
            match steps.last_mut() {
                Some(last) if last.1 == amplitude => last.0 = last.0.saturating_add(nanos),
                _ => {
                    if steps.len() == MAX_STEPS {
                        return Err(Error::Unsupported);
                    }
                    steps.push((nanos, amplitude));
                }
            }
        }
        // Each step rounds to the nearest millisecond, but never down to nothing.
        let timings: Vec<u128> =
            steps.iter().map(|&(nanos, _)| (nanos.saturating_add(500_000) / 1_000_000).max(1)).collect();
        if timings.iter().copied().fold(0, u128::saturating_add) > MAX_MILLIS {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            // Since they add up to at most `MAX_MILLIS`, each fits.
            timings: timings.into_iter().map(|millis| millis as i64).collect(),
            amplitudes: steps.into_iter().map(|(_, amplitude)| amplitude).collect(),
        })
    }

    /// The timings that `Vibrator.vibrate(long[], int)` takes before Android 8.0, which has no amplitudes:
    /// a pause, then a vibration, then a pause, and so on.
    fn on_off_timings(&self) -> Vec<i64> {
        let mut timings = vec![0];
        for (&millis, &amplitude) in self.timings.iter().zip(&self.amplitudes) {
            // Vibrations are at odd indexes, so a pattern that starts with one starts with an empty pause.
            let last_vibrates = timings.len() % 2 == 0;
            match timings.last_mut() {
                Some(last) if last_vibrates == (amplitude > 0) => *last += millis,
                _ => timings.push(millis),
            }
        }
        timings
    }
}

/// Android's amplitude for an intensity: from 1 to 255, or 0 for a pause.
fn amplitude(intensity: f64) -> i32 {
    if intensity > 0.0 {
        // Even the faintest step vibrates.
        ((intensity * 255.0).round() as i32).max(1)
    } else {
        0
    }
}

/// The API level of the version of Android that this device runs, which we only read once.
fn api_level(env: &mut JNIEnv<'_>) -> JniResult<i32> {
    static API_LEVEL: OnceLock<i32> = OnceLock::new();
    if let Some(&api_level) = API_LEVEL.get() {
        return Ok(api_level);
    }
    let api_level = env.get_static_field("android/os/Build$VERSION", "SDK_INT", "I")?.i()?;
    Ok(*API_LEVEL.get_or_init(|| api_level))
}

/// Returns the app's `Vibrator`, or `None` if this device has no vibrator service.
///
/// `Vibrator.cancel()` only stops what the same `Vibrator` started, and each activity gets its own,
/// so we take it from the application context, which keeps one for the life of the process.
fn vibrator<'local>(
    env: &mut JNIEnv<'local>,
    application: &JObject<'_>,
    api_level: i32,
) -> JniResult<Option<JObject<'local>>> {
    // Android 12 (API level 31) deprecated the vibrator service in favor of the vibrator manager's default one.
    let name = env.new_string(if api_level >= 31 { "vibrator_manager" } else { "vibrator" })?;
    let args = [JValue::Object(&name)];
    let service =
        env.call_method(application, "getSystemService", "(Ljava/lang/String;)Ljava/lang/Object;", &args)?.l()?;
    let vibrator = if api_level >= 31 && !service.is_null() {
        env.call_method(&service, "getDefaultVibrator", "()Landroid/os/Vibrator;", &[])?.l()?
    } else {
        service
    };
    Ok((!vibrator.is_null()).then_some(vibrator))
}

/// Returns whether the app has the `VIBRATE` permission, which Android grants to any app that declares it.
///
/// That's settled when the app is installed, and an update restarts it, so we only check once.
fn has_vibrate_permission(env: &mut JNIEnv<'_>, context: &JObject<'_>) -> JniResult<bool> {
    static HAS_PERMISSION: OnceLock<bool> = OnceLock::new();
    if let Some(&has_permission) = HAS_PERMISSION.get() {
        return Ok(has_permission);
    }
    // This is what `checkSelfPermission` does, which Android 6.0 (API level 23) added.
    let pid = env.call_static_method("android/os/Process", "myPid", "()I", &[])?.i()?;
    let uid = env.call_static_method("android/os/Process", "myUid", "()I", &[])?.i()?;
    let permission = env.new_string("android.permission.VIBRATE")?;
    let args = [JValue::Object(&permission), JValue::Int(pid), JValue::Int(uid)];
    // 0 is `PackageManager.PERMISSION_GRANTED`.
    let has_permission = env.call_method(context, "checkPermission", "(Ljava/lang/String;II)I", &args)?.i()? == 0;
    Ok(*HAS_PERMISSION.get_or_init(|| has_permission))
}

/// Calls a method of the `Vibrator` that needs the `VIBRATE` permission, and turns the `SecurityException`
/// that it throws without one into our error, in case it disagrees with `has_vibrate_permission`.
fn call_vibrator(
    env: &mut JNIEnv<'_>,
    vibrator: &JObject<'_>,
    name: &str,
    signature: &str,
    args: &[JValue<'_, '_>],
) -> JniResult<Result<()>> {
    match env.call_method(vibrator, name, signature, args) {
        Ok(_) => Ok(Ok(())),
        Err(jni::errors::Error::JavaException) => {
            // JNI can't check its class while it's still pending.
            let exception = env.exception_occurred()?;
            env.exception_clear()?;
            if env.is_instance_of(&exception, "java/lang/SecurityException")? {
                return Ok(Err(Error::PermissionDenied));
            }
            Err(jni::errors::Error::JavaException)
        }
        Err(error) => Err(error),
    }
}

/// Makes a Java `long[]`. `Waveform` keeps the length far below `i32::MAX`.
fn long_array<'local>(env: &mut JNIEnv<'local>, values: &[i64]) -> JniResult<JLongArray<'local>> {
    let array = env.new_long_array(values.len() as i32)?;
    env.set_long_array_region(&array, 0, values)?;
    Ok(array)
}

/// Makes a Java `int[]`. Every one that we make is far shorter than `i32::MAX`.
fn int_array<'local>(env: &mut JNIEnv<'local>, values: &[i32]) -> JniResult<JIntArray<'local>> {
    let array = env.new_int_array(values.len() as i32)?;
    env.set_int_array_region(&array, 0, values)?;
    Ok(array)
}

/// The context that a function's JNI calls need.
#[derive(Clone, Copy)]
enum Context {
    /// The current activity, whose window plays feedback.
    Activity,
    /// The application, which outlives the app's activities.
    Application,
}

/// Runs `run` with the JNI environment and the given context, and frees the references it makes.
fn with_context<T>(context: Context, run: impl FnOnce(&mut JNIEnv<'_>, &JObject<'_>) -> JniResult<T>) -> Result<T> {
    let result = match context {
        Context::Activity => robius_android_env::with_activity(|env, activity| run_with(env, activity, run)),
        Context::Application => {
            robius_android_env::with_application_context(|env, application| run_with(env, application, run))
        }
    };
    match result {
        Ok(result) => result,
        // `robius-android-env` checks for the context before it calls us. A process that Android started
        // for a broadcast has no activity, and an app that hasn't set `ndk-context`'s context has neither.
        Err(jni::errors::Error::NullPtr(what)) => Err(Error::Unavailable(format!("the app has no {what}"))),
        Err(error) => Err(jni_failed(error)),
    }
}

/// Runs `run` with the given context inside a frame of local references.
///
/// `robius-android-env` only calls us when this thread has no pending Java exception.
fn run_with<T>(
    env: &mut JNIEnv<'_>,
    context: &JObject<'_>,
    run: impl FnOnce(&mut JNIEnv<'_>, &JObject<'_>) -> JniResult<T>,
) -> Result<T> {
    // Scaled feedback makes the most references: about 16, the first time.
    let result = env.with_local_frame(32, |env| run(env, context));
    if result.is_err() {
        // Whatever is pending now is ours, so the caller mustn't be left with it.
        let _ = env.exception_clear();
    }
    result.map_err(jni_failed)
}

fn jni_failed(error: jni::errors::Error) -> Error {
    Error::Unavailable(format!("a JNI call failed: {error}"))
}
