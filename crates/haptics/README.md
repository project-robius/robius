# robius-haptics

Play haptic feedback (vibration motor buzzing) on a phone, tablet, trackpad, mouse, or pen
using pure Rust on any platform, without depending on any particular UI toolkit.

```rust
use std::time::Duration;
use robius_haptics::Feedback;

// Haptics are a nicety, so it's fine if they can't be performed.
let _ = robius_haptics::perform(Feedback::Success);

// A pull-to-refresh gesture began, so prepare for the feedback once it crosses its threshold.
robius_haptics::prepare(Feedback::GestureThresholdActivate);

// A timer went off, so buzz for half a second.
let _ = robius_haptics::vibrate(Duration::from_millis(500));
```

Each type of `Feedback` is named like its counterpart in the platform SDKs, e.g., `Success` or `GestureThresholdActivate`, and each platform plays its native haptic for it, or else its closest one, a short pattern of vibrations on Linux phones, or nothing where its own apps play nothing.
The user's settings still apply, except on Ubuntu Touch before hfd-service 0.2.1: e.g., nothing plays if they turned off haptics or touch feedback, and `perform()` still returns `Ok`, since most platforms don't say.

You can also:
* play feedback more weakly with `perform_with_intensity()`, where the platform can.
* vibrate for a while with `vibrate()`, or play a pattern of vibrations and pauses with `vibrate_pattern()`, and stop them with `stop()`.
* set the pattern of vibrations that a type of feedback plays on Linux phones with `set_pattern()`, e.g., to tune it for the phones you target, and restore its default with `reset_pattern()`. Other platforms play their own haptics, so they ignore it.
* check whether the device can play haptics with `is_supported()`. It can be `false` where `perform()` still plays, e.g., on a Linux phone with feedbackd older than 0.6.0, or on Ubuntu Touch, and `true` where `perform()` plays nothing, e.g., on an iPhone 6s, which can only vibrate.

Any thread can call these functions.
On iOS, UIKit only plays feedback from the main thread, so another thread's calls that play, prepare, or stop something run there later, in order, without making their caller wait.
So from another thread, `vibrate()`, `vibrate_pattern()`, and `stop()` can't return Core Haptics' errors.
On Windows, `InputHapticsManager` plays feedback on the device that last gave input to the thread that plays it.
So a call that plays, prepares, or stops feedback from a thread without a visible window runs on the thread of the app's foreground window, or else of its frontmost visible top-level window, and waits for it.
If the app has neither, or the call can't be posted to that thread, or that thread exits before running it, the call runs on the thread that made it instead.
But on Linux, if any crate in the app turns on zbus's `tokio` feature, don't call them from a D-Bus method that zbus's blocking API serves: a call that looks for feedbackd or hfd-service can hang there, and so can later calls, and the app's other calls through that API.

## Platforms

| Platform | Feedback | Vibrations | Requirements |
| --- | --- | --- | --- |
| macOS | ✅ `NSHapticFeedbackManager` | ❌ | a Force Touch trackpad, with a finger on it |
| iOS | ✅ `UIImpactFeedbackGenerator`, `UISelectionFeedbackGenerator`, and `UINotificationFeedbackGenerator`, on an iPhone 7 or later | ✅ Core Haptics (`CHHapticEngine`) on an iPhone 8 or later with iOS 13+, else the system's vibration (`kSystemSoundID_Vibrate`) | iOS 10+, on an iPhone (iPads and iPod touches have no vibration motor, and an Apple Pencil Pro only plays feedback that's attached to a view), while the app is in the foreground |
| Android | ✅ `View.performHapticFeedback` on the current activity's window, and the `Vibrator` for weaker feedback | ✅ `Vibrator`, which needs the `android.permission.VIBRATE` permission | API 19+, or API 21+ since Rust 1.82, as Rust's Android targets require |
| Windows | ✅ `InputHapticsManager`, on the touchpad, mouse, or pen that last gave the window input, if it has haptics | ❌ | Windows 11 24H2 or later, with its 2026 updates; touchscreens have no haptics |
| Linux | ✅ feedbackd's themed `button-pressed` and `button-released` events for presses and releases, and short patterns through its Haptic interface (feedbackd 0.6.0+) for the other types; or else taps through Ubuntu Touch's hfd-service | ✅ feedbackd's Haptic interface (feedbackd 0.6.0+); ❌ hfd-service | a Linux phone with feedbackd, e.g., with Phosh or Plasma Mobile, or Ubuntu Touch; desktop Linux has no haptics API for apps |

Other platforms, e.g., the web, support none of these.
A Flatpak app needs `--talk-name=org.sigxcpu.Feedback` to reach feedbackd, and `--system-talk-name=com.lomiri.hfd` to reach hfd-service.
Confined Ubuntu Touch apps need no AppArmor policy group for hfd-service: the ubuntu-sdk and ubuntu-webapp templates allow it since 16.04 OTA-16.
On iOS, nothing plays while the app records audio, unless its audio session sets `allowHapticsAndSystemSoundsDuringRecording`, which needs iOS 13.

On Android, `perform()` plays through the current `Activity`'s window, except for weaker feedback, which plays through the `Vibrator`.
Makepad apps get the `Activity` through `robius-use-makepad`.
An app that uses `android-activity` 0.6.1 or newer (e.g., through winit, egui, or Bevy) has to depend on [`robius-android-env`](https://github.com/project-robius/robius-android-env#usage-of-this-crate-for-other-ui-toolkits) and pass it the `Activity` at the start of `android_main`, or else `perform()` returns `Error::Unavailable`:

```rust,ignore
#[unsafe(no_mangle)]
fn android_main(app: android_activity::AndroidApp) {
    // SAFETY: `app` keeps this reference to its Activity valid.
    unsafe { robius_android_env::set_activity(app.activity_as_ptr()) }.unwrap();
    // ...
}
```

On iOS, `prepare()` puts the Taptic Engine in a prepared state for a few seconds, as Apple recommends for feedback that must line up with a gesture.
On Windows, it looks up the device that will play the feedback, and on Linux, unless that type of feedback plays nothing, it connects to feedbackd, or else to hfd-service, which the bus starts if it isn't running. Elsewhere, it does nothing.

### Intensity

`perform_with_intensity()` plays feedback more weakly on iOS 13+, for the types that play an impact, on Android 11 (API 30) and later, on Windows, on touchpads, mice, and the pens that can, and on Linux, for the types that play a pattern through feedbackd's Haptic interface.
Elsewhere, it plays at full intensity, like `perform()`: macOS and older versions of iOS and Android can't change it, and neither can feedbackd's themed events on Linux, nor Ubuntu Touch's hfd-service.

On Android, `View.performHapticFeedback` takes no intensity, so weaker feedback plays through the app's `Vibrator` instead, as the vibrator's primitives that feel like Android's own haptic for that feedback (e.g., `PRIMITIVE_CLICK` for a click), scaled by the intensity.
It plays as touch feedback, so the user's touch feedback settings still apply.
This needs the `android.permission.VIBRATE` permission and a vibrator with those primitives: without either, the feedback plays at full intensity, and so does `TextHandleMove`, which only some devices play.
The primitives' strengths follow Pixels' haptics, as their vibrator HAL played them while it was part of AOSP, until Android 15 QPR2, so on other phones, an intensity just below 1.0 can feel a little stronger or weaker than `perform()`.

### Vibrations

`vibrate()` and `vibrate_pattern()` replace the app's vibration that's still playing, and `stop()` ends it.
`stop()` also stops feedback that's still playing where the platform can: any feedback on Windows, the weaker feedback of `perform_with_intensity()` on Android, and a pattern that `perform()` plays on Linux, except for a tap that's already playing on Ubuntu Touch. Elsewhere, feedback is usually over within a fraction of a second anyway.

* **iOS**: a pattern can last at most an hour. Starting Core Haptics' engine, for the first vibration or after the system stopped it, blocks the main thread briefly.
  Without Core Haptics (before iOS 13, or on an iPhone 7 or older), each step that vibrates plays the system's vibration at full intensity: a buzz of about 0.4 seconds when it starts, and another as each one ends while it lasts, so it rounds up to whole buzzes, which can cover a short pause after it.
  iOS plays one buzz at a time: `stop()` and the next vibration cancel the buzzes that haven't started yet, but one that started plays to its end, and the next vibration's first buzz waits for it.
* **Android**: since Android 8.0 (API 26), each step plays at its own intensity, if the motor can change its amplitude. Otherwise, each step either vibrates at the motor's default strength or pauses.
  A pattern can last at most about 25 days and have at most 700 steps, counting neighboring steps of the same intensity as one.
  Android drops the app's vibrations while a more important one plays, e.g., a ringing call's or an alarm's, and since Android 10 (API 29), while the app isn't in the foreground and runs no foreground service. `vibrate()` still returns `Ok` then.
* **Linux**: feedbackd plays at most 10 steps of up to 10 seconds each. Neighboring steps of the same intensity count as one, a longer step counts as one for each 10 seconds or part of that, and a pause at the end doesn't count, so a pattern can vibrate for at most 100 seconds.
  It vibrates for one thing at a time: a pattern, including one that `perform()` plays, replaces the one that's playing, even another app's, but doesn't start while a themed event vibrates. A themed event doesn't vibrate while a pattern does, but one in a pattern's pause ends the pattern.
  This crate doesn't vibrate through Ubuntu Touch's hfd-service, which can't stop the motor, nor say whether there is one: on a desktop with Lomiri, it vibrates a dummy motor. So there, `vibrate()` and `vibrate_pattern()` return `Error::Unsupported`.

A pattern beyond these limits returns `Error::Unsupported`, and on Linux, so does `set_pattern()`.

### What each platform plays

| `Feedback` | iOS | Android | macOS | Windows | Linux (feedbackd) | Ubuntu Touch (hfd-service) |
| --- | --- | --- | --- | --- | --- | --- |
| `Success` | success notification | `CONFIRM` (API 30+), else `VIRTUAL_KEY` | `generic` | `Success` | 30 ms at 0.7, 100 ms pause, 45 ms at 1.0 | 20 ms, 190 ms pause, 45 ms |
| `Warning` | warning notification | `REJECT` (API 30+), else `LONG_PRESS` | `generic` | `Error` | 45 ms at 1.0, 150 ms pause, 30 ms at 0.7 | 45 ms, 240 ms pause, 20 ms |
| `Error` | error notification | `REJECT` (API 30+), else `LONG_PRESS` | `generic` | `Error` | 35 ms at 0.85, 80 ms pause, 35 ms at 0.85, 80 ms pause, 45 ms at 1.0 | 30 ms, 170 ms pause, 30 ms, 170 ms pause, 45 ms |
| `LightImpact` | light impact | `CONTEXT_CLICK` (API 23+), else `KEYBOARD_TAP` | `generic` | `Hover` | 30 ms at 0.7 | 20 ms |
| `MediumImpact` | medium impact | `KEYBOARD_TAP` | `generic` | `Click` | 35 ms at 0.85 | 30 ms |
| `HeavyImpact` | heavy impact | `LONG_PRESS` | `generic` | `Step` | 45 ms at 1.0 | 45 ms |
| `SoftImpact` | soft impact (iOS 13+), else light impact | `CONTEXT_CLICK` (API 23+), else `KEYBOARD_TAP` | `generic` | `Collide` | 60 ms at 0.5 | 30 ms |
| `RigidImpact` | rigid impact (iOS 13+), else heavy impact | `VIRTUAL_KEY` | `generic` | `Align` | 20 ms at 1.0 | 15 ms |
| `Selection` | selection | `SEGMENT_TICK` (API 34+), else `CONTEXT_CLICK` (API 23+), else `KEYBOARD_TAP` | `levelChange` | `Step` | 20 ms at 0.7 | 10 ms |
| `SegmentFrequentTick` | selection | `SEGMENT_FREQUENT_TICK` (API 34+), else `CLOCK_TICK` (API 21+), else `KEYBOARD_TAP` | `levelChange` | `Hover` | 20 ms at 0.5 | 10 ms |
| `Alignment` | light impact | `SEGMENT_TICK` (API 34+), else `CONTEXT_CLICK` (API 23+), else `KEYBOARD_TAP` | `alignment` | `Align` | 20 ms at 0.7 | 10 ms |
| `LevelChange` | nothing | `SEGMENT_TICK` (API 34+), else `CONTEXT_CLICK` (API 23+), else `KEYBOARD_TAP` | `levelChange` | `Step` | `button-pressed` | 10 ms |
| `ToggleOn` | light impact | `TOGGLE_ON` (API 34+), else `CONTEXT_CLICK` (API 23+), else `KEYBOARD_TAP` | nothing | `Step` | `button-pressed` | 10 ms |
| `ToggleOff` | light impact | `TOGGLE_OFF` (API 34+), else `CLOCK_TICK` (API 21+), else `KEYBOARD_TAP` | nothing | `Step` | `button-pressed` | 10 ms |
| `VirtualKey` | nothing | `VIRTUAL_KEY` | nothing | `Click`, only on pens and some mice | `button-pressed` | 10 ms |
| `VirtualKeyRelease` | nothing | `VIRTUAL_KEY_RELEASE` (API 27+), else nothing | nothing | nothing | `button-released` | 10 ms |
| `KeyboardPress` | light impact | `KEYBOARD_TAP` | nothing | `Click`, only on pens and some mice | `button-pressed` | 10 ms |
| `KeyboardRelease` | nothing | `KEYBOARD_RELEASE` (API 27+), else nothing | nothing | nothing | `button-released` | 10 ms |
| `ContextClick` | heavy impact | `CONTEXT_CLICK` (API 23+), else `KEYBOARD_TAP` | nothing | `Click`, only on pens and some mice | `button-pressed` | 10 ms |
| `LongPress` | heavy impact | `LONG_PRESS` | `generic` | `Step` | `button-pressed` | 10 ms |
| `GestureStart` | nothing | `GESTURE_START` (API 30+), else `VIRTUAL_KEY` | `generic` | `Hover` | `button-pressed` | 10 ms |
| `GestureEnd` | nothing | `GESTURE_END` (API 30+), else `CONTEXT_CLICK` (API 23+), else `KEYBOARD_TAP` | `generic` | `Hover` | `button-released` | 10 ms |
| `GestureThresholdActivate` | medium impact | `GESTURE_THRESHOLD_ACTIVATE` (API 34+), else `CONTEXT_CLICK` (API 23+), else `KEYBOARD_TAP` | `alignment` | `Collide` | `button-pressed` | 10 ms |
| `GestureThresholdDeactivate` | light impact | `GESTURE_THRESHOLD_DEACTIVATE` (API 34+), else `CLOCK_TICK` (API 21+), else `KEYBOARD_TAP` | `alignment` | `Collide` | `button-released` | 10 ms |
| `DragStart` | heavy impact | `DRAG_START` (API 34+), else `LONG_PRESS` | `generic` | `Grow` | `button-pressed` | 10 ms |
| `TextHandleMove` | nothing | `TEXT_HANDLE_MOVE` (API 27+), else nothing | `levelChange` | `Hover` | 20 ms at 0.5 | 10 ms |
| `Hover` | nothing | nothing | nothing | `Hover`, but nothing on a pen without it | nothing | nothing |

On Android, `CONTEXT_CLICK` needs Android 6.0 (API 23) and `CLOCK_TICK` Android 5.0 (API 21). AndroidX's `HapticFeedbackConstantsCompat` plays nothing in their place before then, but this crate plays `KEYBOARD_TAP`, which those versions play as one short buzz by default, closer to a tick than the two buzzes of `VIRTUAL_KEY` and `LONG_PRESS`.

On Windows, a device that lacks a waveform plays its default one instead: `Hover` on touchpads and mice, and `Click` on pens.
Touchpads never play `Click`, since pressing one already feels like a click.

On Linux, each phone's feedback theme tunes how `button-pressed` and `button-released` feel on its motor, but apps can't change their intensity.
feedbackd has no events for impacts, ticks, or how a task went, so those play the short patterns above through its Haptic interface, where 1.0 is the strongest that feedbackd plays, unless the user lowered its maximum haptic strength.
feedbackd 0.6.0 and 0.7.x play patterns at half that strength, while themed events feel the same in every version.
No pattern feels the same on every motor: e.g., the PinePhone's needs taps several times longer than other phones' do.
So `set_pattern()` can change the pattern of any type, and a pattern set for a press or a release plays in place of its themed event.
feedbackd before 0.6.0 can't play patterns, so there a type whose pattern isn't empty plays its themed event, or else `button-pressed`.

On Ubuntu Touch, hfd-service runs the motor at one strength, so each type taps for its own length and number of times, and hfd-service lengthens each tap by the extra time that the phone's device info sets for its motor, if any: e.g., 90 ms on the PinePhone.
That time comes out of the pause after the tap, so the pauses above are 90 ms longer than on feedbackd, for the motor to stop between taps.
A pattern set with `set_pattern()` taps once for each run of its vibrating steps, whatever their intensities.
Since hfd-service 0.2.1, nothing plays there if the user turned off "Other vibrations", which older versions ignore.
