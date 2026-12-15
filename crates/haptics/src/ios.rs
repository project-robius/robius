//! iOS plays feedback through UIKit's feedback generators, and vibrations through Core Haptics,
//! or the system's vibration where Core Haptics can't play. They only play on an iPhone, and not if the user turned
//! off vibration in the accessibility settings: iPads and iPod touches have no vibration motor, and an Apple Pencil Pro
//! only plays feedback from generators attached to a view, which we don't have.
//! Nor do they play while the app records audio, unless its audio session allows haptics and system sounds then,
//! which iOS 13 added. UIKit and Core Haptics only play while the app is in the foreground.
//! UIKit's feedback also needs the System Haptics setting and an iPhone 7 or later: older ones only vibrate.
//!
//! This works on iOS 10 and later, the oldest that Rust supports. Intensities and the soft and rigid impact styles
//! came with iOS 13, so before that, impacts play at their full intensity, and soft and rigid ones play as light
//! and heavy ones.
//!
//! UIKit's generators only work on the main thread, so we keep our vibrations there too. Another thread's calls that
//! play, prepare, or stop something wait in a queue that the main thread runs, without making their caller wait,
//! so only the main thread gets Core Haptics' errors. The main thread runs that queue before each such call of its
//! own, so they run in the order that they were made. A generator's `prepare()` only prepares the Taptic Engine
//! for that generator, so we keep each one that we make and reuse it for the same type of feedback.
//!
//! Core Haptics needs iOS 13 and an iPhone 8 or later. Linking it would stop apps from launching on older versions,
//! so we load it the first time that we need it. A vibration plays a pattern of continuous haptic events
//! on a `CHHapticEngine`. Core Haptics plays each event for at most 30 seconds, so a longer step plays as several
//! in a row, and to bound how many we make, a pattern can last at most an hour. Starting the engine blocks
//! the main thread briefly: on the first vibration, and on the next one after the system stopped the engine,
//! e.g., because it idled or the app was in the background.
//!
//! Elsewhere, an iPhone plays the system's vibration from Audio Services, which lasts about 0.4 seconds
//! at full intensity. Each step that vibrates starts one, and then another as each one ends while it lasts.
//! iOS plays one at a time, so one never starts before the last one ends, even one from an earlier vibration.
//! `stop()` and the next vibration cancel those that haven't started yet, but one that started plays to its end.

use std::{
    cell::RefCell,
    collections::VecDeque,
    ffi::{c_char, c_int, c_void, CStr},
    ptr,
    sync::{Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
    vec,
};

use dispatch2::{DispatchQueue, DispatchTime};
use objc2::{
    available, msg_send,
    rc::{autoreleasepool, Allocated, Retained},
    runtime::{AnyClass, AnyObject},
    MainThreadMarker, MainThreadOnly,
};
use objc2_foundation::{ns_string, NSArray, NSError, NSString};
use objc2_ui_kit::{
    UIImpactFeedbackGenerator, UIImpactFeedbackStyle, UINotificationFeedbackGenerator, UINotificationFeedbackType,
    UISelectionFeedbackGenerator,
};

use crate::{Error, Feedback, Result, VibrationStep};

/// The longest that Core Haptics plays a continuous event.
const MAX_EVENT_DURATION: Duration = Duration::from_secs(30);
/// The longest pattern that we play, which bounds how many events or buzzes we make for it on the main thread.
const MAX_PATTERN_DURATION: Duration = Duration::from_secs(60 * 60);
/// How crisp vibrations feel, from 0.0 (round) to 1.0 (crisp). Core Haptics doesn't document its default,
/// so we pick the middle, the same on every version of iOS.
const SHARPNESS: f32 = 0.5;
/// Core Haptics' `CHHapticTimeImmediate`, which its header defines rather than exports.
const TIME_IMMEDIATE: f64 = 0.0;
/// Core Haptics' codes for a player that stopped because its engine stopped or reset:
/// `EngineNotRunning`, `ServerInterrupted`, and `InvalidPatternPlayer`.
const STOPPED_PLAYER_ERRORS: [isize; 3] = [-4805, -4811, -4812];
/// How long the system's vibration lasts. Apple doesn't say, but it's about 0.4 seconds.
const BUZZ_DURATION: Duration = Duration::from_millis(400);
/// Audio Services' `kSystemSoundID_Vibrate`, the system sound that vibrates an iPhone.
const VIBRATE_SOUND: u32 = 0x0FFF;

/// What a method of Core Haptics that can fail returns.
type Fallible<T> = std::result::Result<T, Retained<NSError>>;

// Audio Services has played the system's vibration since iPhone OS 2, so linking it is fine on every version.
#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {
    fn AudioServicesPlaySystemSound(sound: u32);
}

// These are in libSystem, which every app links. The libc crate has them too, but it would also link libiconv.
extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(library: *mut c_void, name: *const c_char) -> *mut c_void;
    fn sysctlbyname(
        name: *const c_char,
        old: *mut c_void,
        old_length: *mut usize,
        new: *mut c_void,
        new_length: usize,
    ) -> c_int;
}

// `dlopen()`'s modes: bind symbols when they're first used, and don't add them to the global namespace.
const RTLD_LAZY: c_int = 0x1;
const RTLD_LOCAL: c_int = 0x4;

pub(crate) fn perform(feedback: Feedback, intensity: Option<f64>) -> Result<()> {
    let Some(kind) = Kind::of(feedback) else { return Ok(()) };
    on_main(move |mtm| {
        play(mtm, kind, intensity);
        Ok(())
    })
}

/// Plays a type of feedback, at the given intensity where UIKit can change it.
fn play(mtm: MainThreadMarker, kind: Kind, intensity: Option<f64>) {
    GENERATORS.with_borrow_mut(|generators| match kind {
        Kind::Impact(style) => {
            let generator = generators.impact(mtm, style);
            match intensity {
                // `CGFloat` is `f32` on 32-bit iOS.
                Some(intensity) if available!(ios = 13.0) => generator.impactOccurredWithIntensity(intensity as _),
                // Older versions lack intensities, so they play impacts at their full intensity.
                _ => generator.impactOccurred(),
            }
        }
        // These have no intensity.
        Kind::Selection => generators.selection(mtm).selectionChanged(),
        Kind::Notification(kind) => generators.notification(mtm).notificationOccurred(kind),
    });
}

pub(crate) fn prepare(feedback: Feedback) {
    let Some(kind) = Kind::of(feedback) else { return };
    let _ = on_main(move |mtm| {
        GENERATORS.with_borrow_mut(|generators| match kind {
            Kind::Impact(style) => generators.impact(mtm, style).prepare(),
            Kind::Selection => generators.selection(mtm).prepare(),
            Kind::Notification(_) => generators.notification(mtm).prepare(),
        });
        Ok(())
    });
}

pub(crate) fn vibrate(pattern: &[VibrationStep]) -> Result<()> {
    // These fail the same way on any thread, so they're checked here.
    let spans = vibrating_spans(pattern).ok_or(Error::Unsupported)?;
    let core_haptics = core_haptics();
    if core_haptics.is_none() && !is_iphone() {
        return Err(Error::Unsupported);
    }
    let pattern = pattern.to_vec();
    on_main(move |_| {
        VIBRATOR.with_borrow_mut(|vibrator| match core_haptics {
            Some(core_haptics) => {
                let events = core_haptics.events(&pattern).ok_or(Error::Unsupported)?;
                vibrator.play(core_haptics, &events)
            }
            None => vibrator.buzz(spans),
        })
    })
}

pub(crate) fn stop() -> Result<()> {
    on_main(|_| VIBRATOR.with_borrow_mut(Vibrator::stop))
}

/// Runs `f` on the main thread, after the calls that other threads made before it. On the main thread, this runs
/// it right away and returns what it returns. On another thread, this queues it for the main thread without waiting
/// for it, and returns `Ok`.
fn on_main(f: impl FnOnce(MainThreadMarker) -> Result<()> + Send + 'static) -> Result<()> {
    if let Some(mtm) = MainThreadMarker::new() {
        run_queued(mtm);
        return f(mtm);
    }
    let mut queued = QUEUED.lock().unwrap_or_else(PoisonError::into_inner);
    queued.push_back(Box::new(move |mtm| {
        let _ = f(mtm);
    }));
    // Otherwise, a block that we queued earlier hasn't found the queue empty yet, so it runs this call too, unless
    // a call on the main thread runs it first.
    if queued.len() == 1 {
        DispatchQueue::main().exec_async(|| {
            if let Some(mtm) = MainThreadMarker::new() {
                run_queued(mtm);
            }
        });
    }
    Ok(())
}

/// Runs the calls that other threads made, in the order that they made them.
fn run_queued(mtm: MainThreadMarker) {
    loop {
        // Only taking a call holds the lock, so other threads never wait for one to run.
        let call = QUEUED.lock().unwrap_or_else(PoisonError::into_inner).pop_front();
        let Some(call) = call else { return };
        call(mtm);
    }
}

/// The calls that other threads made and the main thread hasn't run yet.
static QUEUED: Mutex<VecDeque<Call>> = Mutex::new(VecDeque::new());

/// A call that another thread made, which the main thread runs.
type Call = Box<dyn FnOnce(MainThreadMarker) + Send>;

/// Every iPhone can vibrate, if not with Core Haptics then with the system's vibration.
pub(crate) fn is_supported() -> bool {
    is_iphone() || core_haptics().is_some()
}

/// iOS has its own haptic for every type of feedback that its apps play one for, so it plays no patterns.
pub(crate) fn set_pattern(_feedback: Feedback, _pattern: &[VibrationStep]) -> Result<()> {
    Ok(())
}

pub(crate) fn reset_pattern(_feedback: Feedback) {}

/// The generator that plays a type of feedback, and how.
enum Kind {
    Impact(UIImpactFeedbackStyle),
    Selection,
    Notification(UINotificationFeedbackType),
}

impl Kind {
    /// Returns how to play the given feedback, or `None` if iOS plays nothing for it.
    fn of(feedback: Feedback) -> Option<Self> {
        use UIImpactFeedbackStyle as Style;

        let kind = match feedback {
            Feedback::Success => Self::Notification(UINotificationFeedbackType::Success),
            Feedback::Warning => Self::Notification(UINotificationFeedbackType::Warning),
            Feedback::Error => Self::Notification(UINotificationFeedbackType::Error),

            Feedback::LightImpact => Self::Impact(Style::Light),
            Feedback::MediumImpact => Self::Impact(Style::Medium),
            Feedback::HeavyImpact => Self::Impact(Style::Heavy),
            Feedback::SoftImpact if available!(ios = 13.0) => Self::Impact(Style::Soft),
            Feedback::RigidImpact if available!(ios = 13.0) => Self::Impact(Style::Rigid),
            // Older versions lack these styles, so we play the closest of theirs.
            Feedback::SoftImpact => Self::Impact(Style::Light),
            Feedback::RigidImpact => Self::Impact(Style::Heavy),

            // Apple's guidelines use selection feedback while a value changes, as UIKit does while a picker's
            // wheel turns, however fast.
            Feedback::Selection | Feedback::SegmentFrequentTick => Self::Selection,
            // Apple's guidelines use an impact when a view snaps into place, and UIKit's light style is for small ones.
            // (UIKit's own alignment feedback, in iOS 17.5, needs a view and a location in it, which we lack.)
            Feedback::Alignment => Self::Impact(Style::Light),
            // UIKit's switches play a light impact when they're turned on or off. Its keyboard plays a light tap
            // for each key that's pressed if the user turned on its haptics, which apps can't check.
            Feedback::ToggleOn | Feedback::ToggleOff | Feedback::KeyboardPress => Self::Impact(Style::Light),
            // UIKit plays a firm impact when a context menu opens, or a long press lifts an item to drag it.
            Feedback::LongPress | Feedback::ContextClick | Feedback::DragStart => Self::Impact(Style::Heavy),
            // UIKit plays an impact when pull-to-refresh or a swipe action crosses its threshold.
            // Crossing back matters less, so we play a lighter one.
            Feedback::GestureThresholdActivate => Self::Impact(Style::Medium),
            Feedback::GestureThresholdDeactivate => Self::Impact(Style::Light),

            // iOS plays nothing when a button or a key (other than the keyboard's) is pressed, when any is
            // released, when a gesture begins or ends, when a text selection handle or the cursor is dragged,
            // or when the pointer hovers. SwiftUI only plays changes in pressure levels on macOS.
            Feedback::VirtualKey
            | Feedback::VirtualKeyRelease
            | Feedback::KeyboardRelease
            | Feedback::GestureStart
            | Feedback::GestureEnd
            | Feedback::TextHandleMove
            | Feedback::Hover
            | Feedback::LevelChange => return None,
        };
        Some(kind)
    }
}

/// Returns whether this device is an iPhone, which all have a vibration motor.
fn is_iphone() -> bool {
    // The model's identifier, e.g., "iPhone10,4". The simulator and Macs give the Mac's architecture instead.
    let mut machine = [0_u8; 32];
    let mut length = machine.len();
    // SAFETY: The name is a C string, and the buffer is as long as we say.
    let result =
        unsafe { sysctlbyname(c"hw.machine".as_ptr(), machine.as_mut_ptr().cast(), &mut length, ptr::null_mut(), 0) };
    result == 0 && machine.starts_with(b"iPhone")
}

/// Returns Core Haptics if it can play on this device, which we load the first time.
fn core_haptics() -> Option<&'static CoreHaptics> {
    static CORE_HAPTICS: OnceLock<Option<CoreHaptics>> = OnceLock::new();
    // Any thread may ask, so this frees what Core Haptics autoreleases even on a thread without a pool.
    CORE_HAPTICS.get_or_init(|| autoreleasepool(|_| CoreHaptics::load())).as_ref()
}

/// The parts of Core Haptics that we use, which we look up once we've loaded it.
struct CoreHaptics {
    engine: &'static AnyClass,
    event: &'static AnyClass,
    event_parameter: &'static AnyClass,
    pattern: &'static AnyClass,
    continuous: &'static NSString,
    intensity: &'static NSString,
    sharpness: &'static NSString,
}

// SAFETY: Classes work on any thread, and these strings are constants that never change or go away.
unsafe impl Send for CoreHaptics {}
// SAFETY: Same as above.
unsafe impl Sync for CoreHaptics {}

impl CoreHaptics {
    /// Loads Core Haptics, or returns `None` if this version of iOS lacks it or this device can't play it.
    fn load() -> Option<Self> {
        if !available!(ios = 13.0) {
            return None;
        }
        let path = c"/System/Library/Frameworks/CoreHaptics.framework/CoreHaptics";
        // SAFETY: The path is a C string. We never unload the framework, so what we look up in it stays valid.
        let library = unsafe { dlopen(path.as_ptr(), RTLD_LAZY | RTLD_LOCAL) };
        if library.is_null() {
            return None;
        }
        // Its classes only exist once it's loaded.
        // SAFETY: Core Haptics exports these names as strings.
        let core_haptics = unsafe {
            Self {
                engine: AnyClass::get(c"CHHapticEngine")?,
                event: AnyClass::get(c"CHHapticEvent")?,
                event_parameter: AnyClass::get(c"CHHapticEventParameter")?,
                pattern: AnyClass::get(c"CHHapticPattern")?,
                continuous: string(library, c"CHHapticEventTypeHapticContinuous")?,
                intensity: string(library, c"CHHapticEventParameterIDHapticIntensity")?,
                sharpness: string(library, c"CHHapticEventParameterIDHapticSharpness")?,
            }
        };
        // SAFETY: This only reads the device's capabilities, and Core Haptics is thread-safe.
        let supports_haptics: bool = unsafe {
            let capabilities: Retained<AnyObject> = msg_send![core_haptics.engine, capabilitiesForHardware];
            msg_send![&capabilities, supportsHaptics]
        };
        supports_haptics.then_some(core_haptics)
    }

    /// Returns the continuous haptic events that play the given pattern, or `None` if it's too long.
    fn events(&self, pattern: &[VibrationStep]) -> Option<Vec<Retained<AnyObject>>> {
        let mut events = Vec::new();
        let mut start = Duration::ZERO;
        for step in pattern {
            let end = start.checked_add(step.duration).filter(|end| *end <= MAX_PATTERN_DURATION)?;
            // A pause is just the time between events.
            if step.intensity > 0.0 {
                let parameters = self.event_parameters(step.intensity);
                let mut time = start;
                while time < end {
                    let duration = (end - time).min(MAX_EVENT_DURATION);
                    // SAFETY: This is Core Haptics' own type of event, with parameters for it, at a time and for
                    // a duration in seconds that Core Haptics accepts.
                    events.push(unsafe {
                        let event: Allocated<AnyObject> = msg_send![self.event, alloc];
                        msg_send![
                            event,
                            initWithEventType: self.continuous,
                            parameters: &*parameters,
                            relativeTime: time.as_secs_f64(),
                            duration: duration.as_secs_f64()
                        ]
                    });
                    time += duration;
                }
            }
            start = end;
        }
        Some(events)
    }

    /// Returns the parameters of an event that vibrates at the given intensity.
    fn event_parameters(&self, intensity: f64) -> Retained<NSArray<AnyObject>> {
        let parameter = |id: &NSString, value: f32| -> Retained<AnyObject> {
            // SAFETY: These are Core Haptics' own IDs of haptic parameters, with values in their range of 0.0 to 1.0.
            unsafe {
                let parameter: Allocated<AnyObject> = msg_send![self.event_parameter, alloc];
                msg_send![parameter, initWithParameterID: id, value: value]
            }
        };
        NSArray::from_retained_slice(&[
            parameter(self.intensity, intensity as f32),
            parameter(self.sharpness, SHARPNESS),
        ])
    }

    /// Makes a pattern of the given events.
    fn pattern(&self, events: &[Retained<AnyObject>]) -> Result<Retained<AnyObject>> {
        let events = NSArray::from_retained_slice(events);
        // SAFETY: The events are valid, and the pattern needs no dynamic parameters.
        let pattern: Fallible<_> = unsafe {
            let pattern: Allocated<AnyObject> = msg_send![self.pattern, alloc];
            msg_send![pattern, initWithEvents: &*events, parameters: &*NSArray::<AnyObject>::new(), error: _]
        };
        pattern.map_err(unavailable)
    }

    /// Makes an engine for our vibrations.
    fn new_engine(&self) -> Result<Retained<AnyObject>> {
        // SAFETY: This takes no arguments, and returns an error if the device has no haptics.
        let engine: Fallible<_> = unsafe {
            let engine: Allocated<AnyObject> = msg_send![self.engine, alloc];
            msg_send![engine, initAndReturnError: _]
        };
        let engine: Retained<AnyObject> = engine.map_err(unavailable)?;
        // SAFETY: These set flags before the engine first starts, which is when they take effect.
        unsafe {
            // We play no audio, and ignoring it also starts haptics sooner.
            let _: () = msg_send![&engine, setPlaysHapticsOnly: true];
            // The engine then stops after about two minutes of idling, to save power, and starts again when we play.
            let _: () = msg_send![&engine, setAutoShutdownEnabled: true];
        }
        Ok(engine)
    }
}

/// Reads a string constant that a library exports, if it does.
///
/// # Safety
///
/// If the library exports the name, it must be an `NSString *const` that lives as long as the process.
unsafe fn string(library: *mut c_void, name: &CStr) -> Option<&'static NSString> {
    // SAFETY: The library is loaded, and the name is a C string.
    let symbol = unsafe { dlsym(library, name.as_ptr()) }.cast::<*const NSString>();
    // SAFETY: The caller promises that a symbol by this name holds a string that lives forever.
    unsafe { symbol.as_ref().and_then(|string| string.as_ref()) }
}

/// Returns the spans of time, from its start, when the given pattern vibrates, or `None` if it's too long.
fn vibrating_spans(pattern: &[VibrationStep]) -> Option<Vec<(Duration, Duration)>> {
    let mut spans = Vec::new();
    let mut start = Duration::ZERO;
    for step in pattern {
        let end = start.checked_add(step.duration).filter(|end| *end <= MAX_PATTERN_DURATION)?;
        // A pause is just the time between spans.
        if step.intensity > 0.0 {
            spans.push((start, end));
        }
        start = end;
    }
    Some(spans)
}

/// Turns an error from Core Haptics into ours.
fn unavailable(error: Retained<NSError>) -> Error {
    Error::Unavailable(error.to_string())
}

// Only the main thread ever uses these. UIKit, Core Haptics, and the system's sounds never call back into us while we
// use them, and other threads' calls and the blocks that time our buzzes only run while we borrow neither, so neither
// is ever borrowed twice.
thread_local! {
    /// The generators that we made.
    static GENERATORS: RefCell<Generators> = RefCell::default();
    /// The engine and player of our vibrations.
    static VIBRATOR: RefCell<Vibrator> = RefCell::default();
}

#[derive(Default)]
struct Generators {
    /// One for each impact style: light, medium, heavy, soft, and rigid.
    impacts: [Option<Retained<UIImpactFeedbackGenerator>>; 5],
    selection: Option<Retained<UISelectionFeedbackGenerator>>,
    notification: Option<Retained<UINotificationFeedbackGenerator>>,
}

impl Generators {
    fn impact(&mut self, mtm: MainThreadMarker, style: UIImpactFeedbackStyle) -> &UIImpactFeedbackGenerator {
        let index = match style {
            UIImpactFeedbackStyle::Light => 0,
            UIImpactFeedbackStyle::Medium => 1,
            UIImpactFeedbackStyle::Heavy => 2,
            UIImpactFeedbackStyle::Soft => 3,
            // Rigid, the only other style that we use.
            _ => 4,
        };
        self.impacts[index].get_or_insert_with(|| {
            // Its replacement (iOS 17.5) attaches each generator to a view, and there may be none yet.
            #[allow(deprecated)]
            UIImpactFeedbackGenerator::initWithStyle(UIImpactFeedbackGenerator::alloc(mtm), style)
        })
    }

    fn selection(&mut self, mtm: MainThreadMarker) -> &UISelectionFeedbackGenerator {
        self.selection.get_or_insert_with(|| UISelectionFeedbackGenerator::new(mtm))
    }

    fn notification(&mut self, mtm: MainThreadMarker) -> &UINotificationFeedbackGenerator {
        self.notification.get_or_insert_with(|| UINotificationFeedbackGenerator::new(mtm))
    }
}

#[derive(Default)]
struct Vibrator {
    /// Our connection to the haptic server, which Apple recommends making once and keeping.
    engine: Option<Retained<AnyObject>>,
    /// The player of our latest vibration, which the next one or `stop()` stops if it's still playing.
    player: Option<Retained<AnyObject>>,
    /// Identifies our latest vibration without Core Haptics. The next vibration and `stop()` change it,
    /// which cancels its buzzes that haven't started yet.
    buzzing: u64,
    /// When our latest buzz started. iOS plays one at a time, so the next one waits for it to end.
    buzzed: Option<Instant>,
}

impl Vibrator {
    /// Plays the given events in place of our vibration that may still be playing.
    fn play(&mut self, core_haptics: &CoreHaptics, events: &[Retained<AnyObject>]) -> Result<()> {
        if events.is_empty() {
            // The pattern was all pauses.
            return self.stop();
        }
        let pattern = core_haptics.pattern(events)?;
        let engine = self.engine(core_haptics)?;
        // The system stops the engine when the app moves to the background or its audio session is
        // interrupted, and it resets after the haptic server fails, so we start it before each vibration.
        // SAFETY: Core Haptics is thread-safe.
        let started: Fallible<()> = unsafe { msg_send![engine, startAndReturnError: _] };
        started.map_err(unavailable)?;
        // SAFETY: The pattern is valid, and Core Haptics is thread-safe.
        let player: Fallible<Retained<AnyObject>> =
            unsafe { msg_send![engine, createPlayerWithPattern: &*pattern, error: _] };
        let player = player.map_err(unavailable)?;
        // Our old vibration only stops once the new one is ready to play.
        self.stop()?;
        // SAFETY: The time is valid, and Core Haptics is thread-safe.
        let started: Fallible<()> = unsafe { msg_send![&player, startAtTime: TIME_IMMEDIATE, error: _] };
        started.map_err(unavailable)?;
        self.player = Some(player);
        Ok(())
    }

    /// Plays the system's vibration during the given spans of time from now, in place of our vibration
    /// that may still be playing.
    fn buzz(&mut self, spans: Vec<(Duration, Duration)>) -> Result<()> {
        self.stop()?;
        self.buzz_during(self.buzzing, Instant::now(), spans.into_iter());
        Ok(())
    }

    /// Plays the system's vibration if our vibration `id`, which started at `start`, vibrates now and our last buzz
    /// ended, and checks again when the next one can play.
    fn buzz_during(&mut self, id: u64, start: Instant, mut spans: vec::IntoIter<(Duration, Duration)>) {
        if self.buzzing != id {
            return;
        }
        let now = Instant::now();
        let time = now.saturating_duration_since(start);
        // Spans that ended, e.g., while the app was suspended, don't play late.
        while spans.as_slice().first().is_some_and(|(_, end)| *end <= time) {
            spans.next();
        }
        let Some(&(span_start, _)) = spans.as_slice().first() else { return };
        let last_end = self.buzzed.map(|buzzed| buzzed + BUZZ_DURATION).filter(|end| *end > now);
        let next = if span_start > time {
            start + span_start
        } else if let Some(last_end) = last_end {
            // iOS would ignore another one while ours plays, even one from an earlier vibration.
            last_end
        } else {
            // SAFETY: This sound only vibrates.
            unsafe { AudioServicesPlaySystemSound(VIBRATE_SOUND) };
            self.buzzed = Some(now);
            // Timers fire late, so we time the next one from when this one started, not from the pattern's start.
            now + BUZZ_DURATION
        };
        // Its nanoseconds fit, since a pattern lasts at most an hour.
        let when = DispatchTime::NOW.time(next.saturating_duration_since(now).as_nanos() as i64);
        // This only fails if the time overflows.
        let _ = DispatchQueue::main().after(when, move || {
            VIBRATOR.with_borrow_mut(|vibrator| vibrator.buzz_during(id, start, spans));
        });
    }

    /// Stops our vibration that may still be playing, and its buzzes that haven't started yet.
    fn stop(&mut self) -> Result<()> {
        self.buzzing += 1;
        let Some(player) = self.player.take() else { return Ok(()) };
        // SAFETY: The time is valid, and Core Haptics is thread-safe.
        let stopped: Fallible<()> = unsafe { msg_send![&player, stopAtTime: TIME_IMMEDIATE, error: _] };
        let Err(error) = stopped else { return Ok(()) };
        // Core Haptics' codes only mean these in its own error domain, which its headers define but don't export.
        if &*error.domain() != ns_string!("com.apple.CoreHaptics") {
            return Err(unavailable(error));
        }
        if STOPPED_PLAYER_ERRORS.contains(&error.code()) {
            // The engine stopped or reset since the player started, which stopped the player too.
            Ok(())
        } else {
            Err(unavailable(error))
        }
    }

    /// Returns our engine, which we make the first time.
    fn engine(&mut self, core_haptics: &CoreHaptics) -> Result<&AnyObject> {
        let engine = match self.engine.take() {
            Some(engine) => engine,
            None => core_haptics.new_engine()?,
        };
        Ok(self.engine.insert(engine))
    }
}
