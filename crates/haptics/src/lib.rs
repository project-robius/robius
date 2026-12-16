//! Play haptic feedback on a phone, tablet, trackpad, mouse, or pen.
//!
//! * [`perform`] performs a type of [`Feedback`], and [`perform_with_intensity`] performs it at a given intensity.
//! * [`prepare`] prepares the haptic hardware for feedback that may soon follow, which reduces its latency.
//! * [`vibrate`] vibrates for a while, and [`vibrate_pattern`] plays a pattern of vibrations and pauses.
//!   [`stop`] stops them.
//! * [`set_pattern`] sets the pattern that a type of feedback plays on Linux phones, which have no haptic of their own
//!   for most types, and [`reset_pattern`] restores its default.
//! * [`is_supported`] returns whether this device can play haptic feedback.
//!
//! Each type of feedback is named like its counterpart in the platform SDKs, and each platform plays
//! its native haptic for it, or else its closest one, a short pattern of vibrations on Linux phones,
//! or nothing where its own apps play nothing. The user's settings still apply, except on Ubuntu
//! Touch before hfd-service 0.2.1: e.g., nothing plays if they turned off haptics or touch feedback.
//!
//! ```no_run
//! use std::time::Duration;
//! use robius_haptics::{Feedback, VibrationStep};
//!
//! // A task succeeded.
//! robius_haptics::perform(Feedback::Success)?;
//!
//! // A pull-to-refresh gesture began, so prepare for the feedback once it crosses its threshold.
//! robius_haptics::prepare(Feedback::GestureThresholdActivate);
//!
//! // A timer went off: buzz twice, the second time more weakly.
//! robius_haptics::vibrate_pattern(&[
//!     VibrationStep { intensity: 1.0, duration: Duration::from_millis(300) },
//!     VibrationStep { intensity: 0.0, duration: Duration::from_millis(200) },
//!     VibrationStep { intensity: 0.5, duration: Duration::from_millis(300) },
//! ])?;
//! # Ok::<(), robius_haptics::Error>(())
//! ```
//!
//! Any thread can call these functions. On iOS, UIKit only plays feedback from the main thread, so another thread's
//! calls that play, prepare, or stop something run there later, in order, without making their caller wait.
//! So from another thread, [`vibrate`], [`vibrate_pattern`], and [`stop`] can't return Core Haptics' errors.
//! On Windows, `InputHapticsManager` plays feedback on the device that last gave input to the thread that plays it.
//! So a call that plays, prepares, or stops feedback from a thread without a visible window runs on the thread of the
//! app's foreground window, or else of its frontmost visible top-level window, and waits for it. If the app has
//! neither, or the call can't be posted to that thread, or that thread exits before running it, the call runs on the
//! thread that made it instead.
//! But on Linux, if any crate in the app turns on zbus's `tokio` feature, don't call them from a D-Bus method that
//! zbus's blocking API serves: a call that looks for feedbackd or hfd-service can hang there, and so can later calls,
//! and the app's other calls through that API.
//! The README lists what each platform plays.

use std::{fmt, time::Duration};

#[cfg_attr(target_os = "android", path = "android.rs")]
#[cfg_attr(target_os = "ios", path = "ios.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
#[cfg_attr(target_os = "windows", path = "windows.rs")]
#[cfg_attr(all(target_os = "linux", not(target_env = "ohos")), path = "linux.rs")]
#[cfg_attr(
    not(any(
        target_os = "android",
        target_os = "ios",
        target_os = "macos",
        target_os = "windows",
        all(target_os = "linux", not(target_env = "ohos")),
    )),
    path = "unsupported.rs"
)]
mod sys;

/// A type of haptic feedback, named like its counterpart in the platform SDKs.
///
/// A platform without a native haptic for a type plays its closest one instead, or a short pattern of vibrations,
/// or nothing if its own apps play nothing then: e.g., iOS plays nothing when a key is released.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Feedback {
    /// A task succeeded.
    Success,
    /// A task produced a warning.
    Warning,
    /// A task failed.
    Error,

    /// A light impact, e.g., a small element snapping into place.
    LightImpact,
    /// A medium impact, e.g., an element snapping into place.
    MediumImpact,
    /// A heavy impact, e.g., a large element snapping into place.
    HeavyImpact,
    /// An impact between soft elements, which give a lot when they collide.
    SoftImpact,
    /// An impact between rigid elements, which barely give when they collide.
    RigidImpact,

    /// The selection changed, e.g., to another item of a list or another point of a slider.
    Selection,
    /// The selection changed among many values in quick succession, e.g., the minutes of a clock face.
    /// Platforms that have a softer haptic for this than for [`Selection`](Self::Selection) play that,
    /// so that it's comfortable to feel often.
    SegmentFrequentTick,
    /// A dragged element snapped into alignment, e.g., with a guide.
    Alignment,
    /// The pressure on a Force Touch control reached another level, e.g., to fast-forward faster.
    LevelChange,

    /// A switch was turned on.
    ToggleOn,
    /// A switch was turned off.
    ToggleOff,

    /// An on-screen key or button was pressed, e.g., a navigation bar button.
    VirtualKey,
    /// An on-screen key or button was released.
    VirtualKeyRelease,
    /// A key of an on-screen keyboard was pressed.
    KeyboardPress,
    /// A key of an on-screen keyboard was released.
    KeyboardRelease,
    /// A context click on an element, e.g., with a mouse's right button or a stylus's button.
    ContextClick,
    /// A long press performed an action, e.g., opening a context menu.
    LongPress,

    /// A gesture began, e.g., swiping across an on-screen keyboard to type a word.
    GestureStart,
    /// A gesture ended.
    GestureEnd,
    /// A gesture, such as pull-to-refresh, crossed the threshold at which releasing it activates its action.
    GestureThresholdActivate,
    /// A gesture crossed back under that threshold, so releasing it no longer activates its action.
    GestureThresholdDeactivate,
    /// A drag and drop began: an element was picked up to be moved.
    DragStart,
    /// A text selection handle or the text cursor moved, e.g., by a character.
    TextHandleMove,

    /// The pointer moved onto an element that can be clicked or dragged.
    Hover,
}

/// One step of a vibration pattern: a vibration, or a pause.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VibrationStep {
    /// How strongly to vibrate, from 0.0 (not at all, for a pause) to 1.0 (as strongly as the device can).
    pub intensity: f64,
    /// How long this step lasts.
    pub duration: Duration,
}

/// Why haptic feedback couldn't be played.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// This platform can't play this haptic feedback, or this crate doesn't support it there:
    /// e.g., macOS can't vibrate.
    Unsupported,
    /// The app lacks a permission that this needs: e.g., vibrating on Android needs `android.permission.VIBRATE`.
    PermissionDenied,
    /// The platform's haptic feedback API couldn't be used right now. The message says why.
    Unavailable(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("this haptic feedback is not supported on this platform"),
            Self::PermissionDenied => f.write_str("the app lacks the permission for this haptic feedback"),
            Self::Unavailable(reason) => write!(f, "haptic feedback is unavailable: {reason}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// Performs the given type of haptic feedback.
///
/// This returns `Ok` even if nothing was felt because the user turned off haptics,
/// or because the device has no haptic hardware: most platforms don't say. See [`is_supported`].
pub fn perform(feedback: Feedback) -> Result<()> {
    sys::perform(feedback, None)
}

/// Performs the given type of haptic feedback at the given intensity,
/// from 0.0 (nothing) to 1.0 (its full intensity, as [`perform`] plays it).
///
/// A platform that can't change the intensity of a type of feedback plays it at its full intensity:
/// e.g., macOS and Ubuntu Touch always do, and so do iOS before iOS 13 and Android before Android 11.
/// The README lists which ones can.
pub fn perform_with_intensity(feedback: Feedback, intensity: f64) -> Result<()> {
    let intensity = clamp_intensity(intensity);
    if intensity == 0.0 {
        return Ok(());
    }
    sys::perform(feedback, Some(intensity))
}

/// Prepares to perform the given type of feedback soon, which reduces its latency,
/// e.g., for feedback that must line up with a gesture.
///
/// Call this when a gesture that may lead to that feedback begins: e.g., iOS only keeps its haptic hardware
/// prepared for a few seconds. Where there's nothing to prepare, or it can't be done, this does nothing.
pub fn prepare(feedback: Feedback) {
    sys::prepare(feedback);
}

/// Vibrates at full intensity for the given duration, replacing the app's vibration that's still playing.
///
/// Only phones and tablets with a vibration motor can vibrate: elsewhere, this returns [`Error::Unsupported`],
/// and so do Linux phones with feedbackd before 0.6.0, which has no vibration API, and Ubuntu Touch, whose
/// hfd-service can't say whether there's a motor, nor stop one.
/// On Android, the app needs the `android.permission.VIBRATE` permission.
/// A zero duration only does what [`stop`] does.
pub fn vibrate(duration: Duration) -> Result<()> {
    vibrate_pattern(&[VibrationStep { intensity: 1.0, duration }])
}

/// Plays the given pattern of vibrations and pauses, in order,
/// replacing the app's vibration that's still playing.
///
/// Like [`vibrate`], this only works on phones and tablets. Steps that last no time are skipped, and a pattern
/// with nothing left only does what [`stop`] does. A pattern that's longer or has more steps than this platform
/// plays returns [`Error::Unsupported`]: e.g., Linux plays at most 10 steps.
pub fn vibrate_pattern(pattern: &[VibrationStep]) -> Result<()> {
    let pattern = normalized(pattern);
    if pattern.is_empty() {
        return stop();
    }
    sys::vibrate(&pattern)
}

/// Stops the vibration that's still playing, if any.
///
/// This also stops feedback that's still playing where the platform can: any feedback on Windows, the weaker
/// feedback of [`perform_with_intensity`] on Android, and a pattern that [`perform`] plays on Linux, except for
/// a tap that's already playing on Ubuntu Touch. Elsewhere, feedback is usually over within a fraction of a second
/// anyway.
pub fn stop() -> Result<()> {
    sys::stop()
}

/// Returns whether this device can play haptic feedback: e.g., `false` on a phone without a vibration motor,
/// or a Mac without a Force Touch trackpad.
///
/// It can be `false` where [`perform`] still plays something: e.g., on a Linux phone, feedbackd before 0.6.0
/// plays feedback, but not vibrations, and Ubuntu Touch's hfd-service can't say whether there's a motor.
/// And it can be `true` where [`perform`] plays nothing: e.g., an iPhone 6s plays vibrations, but not feedback.
pub fn is_supported() -> bool {
    sys::is_supported()
}

/// Sets the pattern of vibrations that a type of feedback plays on Linux phones.
///
/// feedbackd on Linux phones only has themed feedback for presses and releases, so there the other types play
/// a short pattern instead, and Ubuntu Touch's hfd-service has no feedback of its own, so there every type plays
/// one. Phones' motors differ, so no pattern feels the same on all of them: this lets an app tune each one for the
/// phones it targets. [`perform_with_intensity`] scales a pattern by its intensity, which themed feedback can't do,
/// so a pattern set for a press or a release plays in place of its themed feedback. hfd-service can't change the
/// motor's strength, so there each run of vibrating steps plays as one tap, whatever their intensities.
/// An empty pattern plays nothing, and [`Feedback::Hover`]'s is empty by default. feedbackd before 0.6.0 can't
/// play patterns, so there a type whose pattern isn't empty plays its themed feedback, or else `button-pressed`.
/// Other platforms play their own haptic for each type, or nothing where their own apps play nothing, so they
/// ignore patterns.
///
/// On Linux, Ubuntu Touch included, returns [`Error::Unsupported`] if the pattern is longer or has more steps
/// than feedbackd plays, like [`vibrate_pattern`]. Elsewhere, this returns `Ok`.
pub fn set_pattern(feedback: Feedback, pattern: &[VibrationStep]) -> Result<()> {
    sys::set_pattern(feedback, &normalized(pattern))
}

/// Restores the default of what a type of feedback plays, after [`set_pattern`].
pub fn reset_pattern(feedback: Feedback) {
    sys::reset_pattern(feedback);
}

/// Drops the steps of a pattern that last no time, and clamps the others' intensities.
fn normalized(pattern: &[VibrationStep]) -> Vec<VibrationStep> {
    pattern
        .iter()
        .filter(|step| !step.duration.is_zero())
        .map(|step| VibrationStep { intensity: clamp_intensity(step.intensity), duration: step.duration })
        .collect()
}

/// Clamps an intensity to the range from 0.0 to 1.0, where NaN is 0.0.
fn clamp_intensity(intensity: f64) -> f64 {
    if intensity.is_nan() {
        0.0
    } else {
        intensity.clamp(0.0, 1.0)
    }
}
