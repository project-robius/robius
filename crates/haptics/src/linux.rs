//! Linux phones play haptic feedback through feedbackd, which Phosh and Plasma Mobile use, over the session bus,
//! or else through hfd-service, which Ubuntu Touch uses, over the system bus. Desktop Linux has no haptics API for
//! apps, so without either of them nothing is supported.
//!
//! Presses, toggles, and the starts of gestures trigger feedbackd's themed `button-pressed` event, and releases and
//! the ends of gestures `button-released`. The user's feedback theme tunes these for each phone's motor, but they take
//! no intensity. Phosh plays `button-pressed` for its own buttons and long presses. We pass the "quiet" profile hint,
//! so that they never play the sounds that the "full" profile adds.
//!
//! feedbackd has no events for impacts, ticks, or how a task went, so those play our own short patterns through its
//! Haptic interface, scaled by the intensity. `Hover` plays nothing, as in Phosh and Plasma Mobile. No pattern feels
//! the same on every motor: e.g., the PinePhone's slow one needs taps several times longer than other phones do. So an
//! app can set the pattern that any type of feedback plays, and one set for a press or a release plays in place of its
//! event, since a pattern takes an intensity. feedbackd 0.6.0 added the Haptic interface, and only has it if it found a
//! haptic motor when it started. Without it, a type whose pattern isn't empty triggers its event, or else
//! `button-pressed`, and `vibrate` isn't supported.
//!
//! The user's feedback profile applies to events and patterns alike, globally and per app: e.g., "silent" turns
//! haptics off. Since 0.6.0, feedbackd vibrates for one thing at a time: a pattern replaces the one that's playing,
//! but an event doesn't vibrate while a pattern does, nor a pattern while an event does. An event that vibrates in
//! a pattern's pause ends the pattern. feedbackd plays at most 10 steps of a pattern, of up to 10 seconds each, so we
//! join neighboring steps of the same intensity and split longer ones, and return `Error::Unsupported` if that still
//! needs too many.
//!
//! hfd only runs the motor for a while, at its one strength, so the intensity changes nothing there. Instead, each
//! type of feedback taps for its own length and number of times: what triggers feedbackd's events, and ticks, tap
//! for 10 ms like Lomiri's buttons and keyboard, impacts for longer, and how a task went two or three times. An app's
//! pattern taps for each run of its vibrating steps, whatever their intensities, with its pauses in between. We time
//! the taps ourselves, since hfd only plays patterns since 0.2.2, and apps can't ask which version it is. Since
//! 0.2.1, nothing plays if the user turned off "Other vibrations".
//!
//! Lomiri brings hfd to desktops too, where it finds no motor and vibrates a dummy one without saying so, and apps
//! can't look for a motor themselves. So with hfd, `is_supported` is `false`, and `vibrate` isn't supported, since it
//! would return `Ok` without vibrating. Nor could we stop a vibration, since hfd can't stop the motor, so `stop` only
//! keeps our later taps from playing.
//!
//! A Flatpak app needs `--talk-name=org.sigxcpu.Feedback`, or feedbackd is hidden from it,
//! and `--system-talk-name=com.lomiri.hfd` for hfd-service.

use std::{
    collections::HashMap,
    env,
    io::ErrorKind,
    mem,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, TryRecvError},
        Mutex, PoisonError, RwLock,
    },
    thread,
    time::{Duration, Instant},
};

use zbus::{
    blocking::{connection, Connection},
    message::{self, Flags},
    zvariant::Value,
    Message,
};

use crate::{Error, Feedback, Result, VibrationStep};

const SERVICE: &str = "org.sigxcpu.Feedback";
const PATH: &str = "/org/sigxcpu/Feedback";
const FEEDBACK_INTERFACE: &str = "org.sigxcpu.Feedback";
const HAPTIC_INTERFACE: &str = "org.sigxcpu.Feedback.Haptic";

const BUTTON_PRESSED: &str = "button-pressed";
const BUTTON_RELEASED: &str = "button-released";

const HFD_SERVICE: &str = "com.lomiri.hfd";
const HFD_PATH: &str = "/com/lomiri/hfd";
const VIBRATOR_INTERFACE: &str = "com.lomiri.hfd.Vibrator";

/// feedbackd plays at most this many steps of a pattern, and cuts each one off after `MAX_STEP_MS`.
const MAX_STEPS: usize = 10;
const MAX_STEP_MS: u32 = 10_000;

/// Since late 2021, hfd rejects a tap longer than this.
const MAX_TAP_MS: u32 = 60_000;

/// How long we wait for feedbackd or the bus to answer, e.g., while the bus starts feedbackd or hfd.
const METHOD_TIMEOUT: Duration = Duration::from_secs(1);
/// How long we wait to look for feedbackd and hfd again after they were unavailable,
/// so that a broken bus or service doesn't hold up every call.
const RETRY_DELAY: Duration = Duration::from_secs(30);

pub(crate) fn perform(feedback: Feedback, intensity: Option<f64>) -> Result<()> {
    let app_pattern = app_pattern(feedback);
    let pattern = pattern(feedback, app_pattern.as_deref(), intensity.unwrap_or(1.0));
    if pattern.as_ref().is_some_and(Vec::is_empty) {
        // Without looking for a service, which the bus would start for nothing. hfd plays nothing then either.
        return Ok(());
    }
    with_service(|service| match service {
        Found::Feedbackd(feedbackd) => match pattern {
            Some(pattern) if feedbackd.has_haptic => feedbackd.vibrate(&pattern),
            // Presses and releases trigger their event, and so does a pattern without the Haptic interface,
            // since a themed tap is the closest that feedbackd plays then.
            _ => feedbackd.trigger(event(feedback)),
        },
        Found::Hfd(hfd) => hfd.play(app_pattern.as_deref().unwrap_or_else(|| hfd_pattern(feedback))),
    })
}

pub(crate) fn prepare(feedback: Feedback) {
    // The first call connects to the bus and looks for a service, which may start it, so do that now,
    // unless this feedback plays nothing.
    if !pattern(feedback, app_pattern(feedback).as_deref(), 1.0).as_ref().is_some_and(Vec::is_empty) {
        let _ = with_service(|_| Ok(()));
    }
}

/// hfd can't stop the motor, as `stop` and a new vibration must, and it would return `Ok` without a motor.
pub(crate) fn vibrate(pattern: &[VibrationStep]) -> Result<()> {
    let steps = haptic_steps(pattern)?;
    with_service(|service| match service {
        Found::Feedbackd(feedbackd) if feedbackd.has_haptic => {
            if steps.is_empty() {
                // It was all pauses, which replace our pattern with nothing.
                feedbackd.end_pattern()
            } else {
                feedbackd.vibrate(&steps)
            }
        }
        _ => Err(Error::Unsupported),
    })
}

pub(crate) fn stop() -> Result<()> {
    with_service(|service| match service {
        // Our themed events are short taps that end on their own, so we don't wait for their ids to end them early.
        Found::Feedbackd(feedbackd) => feedbackd.end_pattern(),
        // hfd can't stop the motor, so only the taps that haven't started yet can be kept from playing.
        Found::Hfd(hfd) => {
            hfd.end_pattern();
            Ok(())
        }
    })
}

/// feedbackd only has its Haptic interface if it found a haptic motor when it started. Before 0.6.0, it had none,
/// so with those versions this is `false` even if their themed events vibrate: they don't say whether they can.
/// hfd never says whether it found a motor, so with it this is `false` too.
pub(crate) fn is_supported() -> bool {
    with_service(|service| Ok(matches!(service, Found::Feedbackd(feedbackd) if feedbackd.has_haptic))).unwrap_or(false)
}

/// feedbackd's themes only tune the events of presses and releases, and hfd has no themes, so an app can set
/// the pattern of any type of feedback, to suit the phones it targets. It's checked against feedbackd's limits now,
/// since it plays later. hfd could play more steps, but we don't look for a service until feedback plays,
/// so that this never waits for one.
pub(crate) fn set_pattern(feedback: Feedback, pattern: &[VibrationStep]) -> Result<()> {
    let steps = haptic_steps(pattern)?;
    let mut patterns = PATTERNS.write().unwrap_or_else(PoisonError::into_inner);
    patterns.get_or_insert_with(HashMap::new).insert(feedback, steps);
    Ok(())
}

pub(crate) fn reset_pattern(feedback: Feedback) {
    let mut patterns = PATTERNS.write().unwrap_or_else(PoisonError::into_inner);
    if let Some(patterns) = patterns.as_mut() {
        patterns.remove(&feedback);
    }
}

/// The patterns that the app set, as feedbackd's steps, by the type of feedback that plays them.
/// They're kept apart from our connection to a service, so that setting one never waits for it.
static PATTERNS: RwLock<Option<Patterns>> = RwLock::new(None);

type Patterns = HashMap<Feedback, Vec<(f64, u32)>>;

/// The pattern that the app set for a type of feedback, if any.
fn app_pattern(feedback: Feedback) -> Option<Vec<(f64, u32)>> {
    let patterns = PATTERNS.read().unwrap_or_else(PoisonError::into_inner);
    patterns.as_ref()?.get(&feedback).cloned()
}

/// The pattern that a type of feedback plays on feedbackd, scaled by the intensity: the app's, else ours,
/// or `None` for the presses and releases that trigger their event instead.
fn pattern(feedback: Feedback, app_pattern: Option<&[(f64, u32)]>, intensity: f64) -> Option<Vec<(f64, u32)>> {
    let pattern = app_pattern.or_else(|| default_pattern(feedback))?;
    Some(pattern.iter().map(|&(magnitude, ms)| (magnitude * intensity, ms)).collect())
}

/// Steps of (magnitude, milliseconds), as feedbackd's Haptic interface takes them, where a magnitude of 0.0 is a pause.
type Pattern = &'static [(f64, u32)];

// Phones' feedback themes tap a button for 13 to 45 ms at 0.5, since feedbackd's default of 7 ms at 0.2 proved
// too weak on several of them, and the PinePhone's slow motor needs 80 ms. Ticks can come many at a time,
// so they're light, but a little longer than the shortest taps, so that they're still felt.
// Impacts grow from there, up to as long as the longest taps.
const TEXTURE_TICK: Pattern = &[(0.5, 20)];
const TICK: Pattern = &[(0.7, 20)];
const LIGHT: Pattern = &[(0.7, 30)];
const MEDIUM: Pattern = &[(0.85, 35)];
const HEAVY: Pattern = &[(1.0, 45)];
// Soft elements give a lot when they collide, so the impact is weaker but longer, and rigid ones barely do.
const SOFT: Pattern = &[(0.5, 60)];
const RIGID: Pattern = &[(1.0, 20)];
// A success taps twice, rising, a warning twice, falling, and an error three times.
// Their pauses are long enough for a motor to stop between taps.
const SUCCESS: Pattern = &[(0.7, 30), (0.0, 100), (1.0, 45)];
const WARNING: Pattern = &[(1.0, 45), (0.0, 150), (0.7, 30)];
const ERROR: Pattern = &[(0.85, 35), (0.0, 80), (0.85, 35), (0.0, 80), (1.0, 45)];

/// The pattern that a type of feedback plays on feedbackd unless the app set one,
/// or `None` if it triggers its event instead.
fn default_pattern(feedback: Feedback) -> Option<Pattern> {
    match feedback {
        // The user's theme tunes these events for the phone's motor.
        Feedback::VirtualKey
        | Feedback::KeyboardPress
        | Feedback::ContextClick
        | Feedback::LongPress
        | Feedback::DragStart
        | Feedback::LevelChange
        | Feedback::ToggleOn
        | Feedback::ToggleOff
        | Feedback::GestureStart
        | Feedback::GestureThresholdActivate
        | Feedback::VirtualKeyRelease
        | Feedback::KeyboardRelease
        | Feedback::GestureEnd
        | Feedback::GestureThresholdDeactivate => None,
        Feedback::SegmentFrequentTick | Feedback::TextHandleMove => Some(TEXTURE_TICK),
        Feedback::Selection | Feedback::Alignment => Some(TICK),
        Feedback::LightImpact => Some(LIGHT),
        Feedback::MediumImpact => Some(MEDIUM),
        Feedback::HeavyImpact => Some(HEAVY),
        Feedback::SoftImpact => Some(SOFT),
        Feedback::RigidImpact => Some(RIGID),
        Feedback::Success => Some(SUCCESS),
        Feedback::Warning => Some(WARNING),
        Feedback::Error => Some(ERROR),
        // Phosh and Plasma Mobile play nothing when a pointer moves onto something.
        Feedback::Hover => Some(&[]),
    }
}

/// The event from feedbackd's Event naming spec whose themed feedback plays for a press or a release,
/// or for a pattern without the Haptic interface.
///
/// The spec gives apps two events for input: `button-pressed`, which Phosh plays for its buttons, list rows,
/// and long presses, and `button-released`. It keeps `key-pressed` for the system's on-screen keyboards.
fn event(feedback: Feedback) -> &'static str {
    match feedback {
        // Phosh plays nothing on a release, but themes tune `button-released` too.
        // Ending a gesture, or backing out of its threshold, lets go like releasing a button.
        Feedback::VirtualKeyRelease
        | Feedback::KeyboardRelease
        | Feedback::GestureEnd
        | Feedback::GestureThresholdDeactivate => BUTTON_RELEASED,
        _ => BUTTON_PRESSED,
    }
}

// hfd runs the motor at one strength, so its taps differ by length: a longer one feels stronger. Lomiri's buttons
// and keyboard tap for 10 ms, as presses, releases, and ticks do here, and hfd lengthens each tap by the extra time
// that the phone's device info sets for its motor, if any. Impacts grow from there, like on feedbackd,
// but a soft impact can't be weaker, so it taps like a medium one, and a rigid one is shorter than a light one.
const HFD_TAP: Pattern = &[(1.0, 10)];
const HFD_RIGID: Pattern = &[(1.0, 15)];
const HFD_LIGHT: Pattern = &[(1.0, 20)];
const HFD_MEDIUM: Pattern = &[(1.0, 30)];
const HFD_HEAVY: Pattern = &[(1.0, 45)];
// A success taps twice, longer the second time, a warning twice, shorter the second time, and an error three times.
// Their pauses are 90 ms longer than on feedbackd, since hfd lengthens each tap into the pause after it,
// by 90 ms on the PinePhone, which would leave its motor little or no time to stop between taps.
const HFD_SUCCESS: Pattern = &[(1.0, 20), (0.0, 190), (1.0, 45)];
const HFD_WARNING: Pattern = &[(1.0, 45), (0.0, 240), (1.0, 20)];
const HFD_ERROR: Pattern = &[(1.0, 30), (0.0, 170), (1.0, 30), (0.0, 170), (1.0, 45)];

/// The pattern that a type of feedback plays on hfd unless the app set one.
fn hfd_pattern(feedback: Feedback) -> Pattern {
    match feedback {
        // Lomiri's buttons and keyboard tap the same for a press, a long press, or a change of the key under
        // the finger.
        Feedback::VirtualKey
        | Feedback::KeyboardPress
        | Feedback::ContextClick
        | Feedback::LongPress
        | Feedback::DragStart
        | Feedback::LevelChange
        | Feedback::ToggleOn
        | Feedback::ToggleOff
        | Feedback::GestureStart
        | Feedback::GestureThresholdActivate
        | Feedback::VirtualKeyRelease
        | Feedback::KeyboardRelease
        | Feedback::GestureEnd
        | Feedback::GestureThresholdDeactivate
        | Feedback::SegmentFrequentTick
        | Feedback::TextHandleMove
        | Feedback::Selection
        | Feedback::Alignment => HFD_TAP,
        Feedback::LightImpact => HFD_LIGHT,
        Feedback::MediumImpact | Feedback::SoftImpact => HFD_MEDIUM,
        Feedback::HeavyImpact => HFD_HEAVY,
        Feedback::RigidImpact => HFD_RIGID,
        Feedback::Success => HFD_SUCCESS,
        Feedback::Warning => HFD_WARNING,
        Feedback::Error => HFD_ERROR,
        Feedback::Hover => &[],
    }
}

/// Converts a pattern to hfd's taps of (start, milliseconds), from the pattern's start. A tap can't change its
/// strength, so neighboring vibrating steps join into one, up to the longest tap that hfd plays.
fn taps(pattern: &[(f64, u32)]) -> Vec<(u64, u32)> {
    let mut taps: Vec<(u64, u32)> = Vec::new();
    let mut at = 0;
    for &(magnitude, ms) in pattern {
        if magnitude > 0.0 {
            match taps.last_mut() {
                Some((start, length)) if *start + u64::from(*length) == at && *length + ms <= MAX_TAP_MS => {
                    *length += ms;
                }
                _ => taps.push((at, ms)),
            }
        }
        at += u64::from(ms);
    }
    taps
}

/// Our connection to feedbackd or hfd, kept for the app's whole life, since feedbackd ends the events of an app
/// whose connection closes; or why we didn't find either.
static HAPTICS: Mutex<Haptics> = Mutex::new(Haptics::Unknown);

enum Haptics {
    /// We haven't looked for a service yet, or our connection to it broke.
    Unknown,
    Found(Found),
    /// We look again after `retry_at`, if what kept us from a service may pass.
    Missing {
        error: Error,
        retry_at: Option<Instant>,
    },
}

/// The service that plays our feedback: feedbackd, or else hfd.
enum Found {
    Feedbackd(Feedbackd),
    Hfd(Hfd),
}

struct Feedbackd {
    connection: Connection,
    /// The app's desktop file id, which feedbackd keys the user's per-app settings by.
    app_id: String,
    has_haptic: bool,
    /// When the last pattern that we played ends, so that we don't end other apps' patterns after ours is over.
    pattern_end: Option<Instant>,
}

impl Feedbackd {
    /// Triggers the user's themed feedback for an event.
    fn trigger(&self, event: &str) -> Result<()> {
        // A hint can only lower the user's profile, so "silent" still turns this off.
        let hints = HashMap::from([("profile", Value::from("quiet"))]);
        // A timeout of -1 plays each of the event's feedbacks once.
        let call = method_call(FEEDBACK_INTERFACE, "TriggerFeedback")
            .and_then(|call| call.build(&(self.app_id.as_str(), event, hints, -1_i32)));
        self.send(call)
    }

    /// Plays a pattern on the haptic motor, replacing the one that's playing, even if another app's.
    fn vibrate(&mut self, pattern: &[(f64, u32)]) -> Result<()> {
        // feedbackd's timer for the whole pattern can fire before a late last step starts, and then nothing removes
        // that step's effect, which leaves the motor busy for good: every later event and pattern skips it.
        // Each step removes the previous step's effect, so we end a pattern with a pause where there's room.
        let mut pattern = pattern.to_vec();
        if pattern.last().is_some_and(|&(magnitude, _)| magnitude != 0.0) && pattern.len() < MAX_STEPS {
            pattern.push((0.0, 1));
        }
        let call =
            method_call(HAPTIC_INTERFACE, "Vibrate").and_then(|call| call.build(&(self.app_id.as_str(), &pattern)));
        self.send(call)?;
        let duration = pattern.iter().map(|&(_, ms)| u64::from(ms)).sum();
        self.pattern_end = Instant::now().checked_add(Duration::from_millis(duration));
        Ok(())
    }

    /// Ends our pattern if it may still be playing.
    fn end_pattern(&mut self) -> Result<()> {
        match self.pattern_end {
            // An empty pattern ends whichever one is playing, so only send it while ours may be.
            Some(end) if end > Instant::now() => self.vibrate(&[]),
            _ => Ok(()),
        }
    }

    /// Sends a call without waiting for feedbackd's reply, since apps call us from their UI thread.
    /// The reply is only an event's id, for ending it early, or whether a pattern played.
    fn send(&self, call: zbus::Result<Message>) -> Result<()> {
        call.and_then(|call| self.connection.send(&call))
            .map_err(|error| Error::Unavailable(format!("couldn't send to feedbackd: {error}")))
    }
}

/// Starts a call to one of feedbackd's methods that doesn't expect a reply.
fn method_call(interface: &'static str, method: &'static str) -> zbus::Result<message::Builder<'static>> {
    Message::method_call(PATH, method)?.destination(SERVICE)?.interface(interface)?.with_flags(Flags::NoReplyExpected)
}

struct Hfd {
    connection: Connection,
    /// Dropping this ends the thread that plays the rest of our pattern.
    pattern: Option<mpsc::Sender<()>>,
}

impl Hfd {
    /// Plays a pattern's taps, in place of the rest of our last one.
    fn play(&mut self, pattern: &[(f64, u32)]) -> Result<()> {
        let start = Instant::now();
        self.end_pattern();
        let mut taps = taps(pattern).into_iter().peekable();
        if let Some((_, ms)) = taps.next_if(|&(at, _)| at == 0) {
            self.vibrate(ms)?;
        }
        let later: Vec<_> = taps.collect();
        if !later.is_empty() {
            let (sender, ended) = mpsc::channel();
            // Without a thread, only the tap that starts now plays.
            if thread::Builder::new().spawn(move || play_later(start, later, &ended)).is_ok() {
                self.pattern = Some(sender);
            }
        }
        Ok(())
    }

    /// Keeps the rest of our pattern from playing.
    fn end_pattern(&mut self) {
        self.pattern = None;
    }

    /// Runs the motor for a while, without waiting for hfd's reply, since apps call us from their UI thread.
    /// The reply only says whether the user allows the vibration. We still ask for it, since hfd 0.2.1 and later
    /// send it anyway, and the system bus logs each reply that it didn't expect.
    fn vibrate(&self, ms: u32) -> Result<()> {
        let call = Message::method_call(HFD_PATH, "vibrate")
            .and_then(|call| call.destination(HFD_SERVICE))
            .and_then(|call| call.interface(VIBRATOR_INTERFACE))
            .and_then(|call| call.build(&(ms as i32,)));
        call.and_then(|call| self.connection.send(&call))
            .map_err(|error| Error::Unavailable(format!("couldn't send to hfd-service: {error}")))
    }
}

/// Plays the later taps of our pattern at their times from its start, until it ends.
fn play_later(start: Instant, taps: Vec<(u64, u32)>, ended: &mpsc::Receiver<()>) {
    for (at, ms) in taps {
        // Nothing is sent on the channel, so it only stops waiting early when our pattern ends.
        let wait = (start + Duration::from_millis(at)).saturating_duration_since(Instant::now());
        if ended.recv_timeout(wait) != Err(RecvTimeoutError::Timeout) {
            return;
        }
        let mut haptics = HAPTICS.lock().unwrap_or_else(PoisonError::into_inner);
        // It may also have ended while we waited for the lock.
        let (Haptics::Found(Found::Hfd(hfd)), Err(TryRecvError::Empty)) = (&*haptics, ended.try_recv()) else {
            return;
        };
        if hfd.vibrate(ms).is_err() {
            // As in `with_service_here`, a failed send means that the connection broke.
            *haptics = Haptics::Unknown;
            return;
        }
    }
}

/// Runs `f` with feedbackd or hfd on a thread of its own, unless one of our connections showed that zbus uses
/// async-io. If any crate in the app turns on zbus's `tokio` feature, zbus's blocking calls panic on a thread that
/// runs tokio's async tasks, and apps may call us from one. But waiting for that thread can take milliseconds
/// while every core is busy. And with that feature, looking for feedbackd or hfd can still hang in a D-Bus method
/// that zbus's blocking API serves: while the method waits for us, zbus's runtime may not wake another thread
/// to drive its I/O.
fn with_service<T: Send>(f: impl FnOnce(&mut Found) -> Result<T> + Send) -> Result<T> {
    if ASYNC_IO.load(Ordering::Relaxed) {
        return with_service_here(f);
    }
    thread::scope(|scope| match thread::Builder::new().spawn_scoped(scope, || with_service_here(f)) {
        Ok(thread) => thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
        Err(error) => Err(Error::Unavailable(format!("couldn't start a thread for D-Bus: {error}"))),
    })
}

/// Whether one of our connections showed that zbus uses async-io, whose executor runs the task that reads each
/// connection. With zbus's `tokio` feature, its executor never has a task, so this stays `false`.
static ASYNC_IO: AtomicBool = AtomicBool::new(false);

/// Notes whether zbus uses async-io, from a connection that we just made.
fn note_executor(connection: &Connection) {
    if !connection.inner().executor().is_empty() {
        ASYNC_IO.store(true, Ordering::Relaxed);
    }
}

/// Runs `f` with feedbackd or hfd on this thread, first looking for them if we haven't yet.
fn with_service_here<T>(f: impl FnOnce(&mut Found) -> Result<T>) -> Result<T> {
    let mut haptics = HAPTICS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Haptics::Missing { error, retry_at } = &*haptics {
        if !retry_at.is_some_and(|retry_at| Instant::now() >= retry_at) {
            return Err(error.clone());
        }
    }
    let mut found = match mem::replace(&mut *haptics, Haptics::Unknown) {
        Haptics::Found(found) => found,
        Haptics::Unknown | Haptics::Missing { .. } => match find() {
            Ok(found) => found,
            Err(error) => {
                // A service being unavailable may pass, but none gets installed or allowed while the app runs.
                let retry_at = match error {
                    Error::Unavailable(_) => Instant::now().checked_add(RETRY_DELAY),
                    _ => None,
                };
                *haptics = Haptics::Missing { error: error.clone(), retry_at };
                return Err(error);
            }
        },
    };
    let result = f(&mut found);
    // Only a failed send is unavailable, and it means that the connection broke, so we reconnect next time.
    if !matches!(result, Err(Error::Unavailable(_))) {
        *haptics = Haptics::Found(found);
    }
    result
}

/// Looks for feedbackd, and if it's missing for good, for hfd.
fn find() -> Result<Found> {
    match find_feedbackd() {
        Ok(feedbackd) => Ok(Found::Feedbackd(feedbackd)),
        // If hfd is missing too, we return why feedbackd is, e.g., that the app's sandbox denies it.
        Err(missing @ (Error::Unsupported | Error::PermissionDenied)) => find_hfd()?.map(Found::Hfd).ok_or(missing),
        Err(error) => Err(error),
    }
}

/// Connects to the system bus, and asks it to start hfd, or returns `None` if it's not there.
fn find_hfd() -> Result<Option<Hfd>> {
    // An address that zbus can't parse doesn't change while the app runs.
    let Ok(builder) = connection::Builder::system() else { return Ok(None) };
    let connection = match builder.method_timeout(METHOD_TIMEOUT).build() {
        Ok(connection) => connection,
        // E.g., a Flatpak app that may not use the system bus, a sandbox that denies it, or a stale socket,
        // none of which pass while the app runs.
        Err(zbus::Error::InputOutput(error))
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::PermissionDenied | ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(Error::Unavailable(format!("couldn't connect to the system bus: {error}"))),
    };
    note_executor(&connection);
    // Ubuntu Touch's AppArmor policy only lets apps call hfd's Vibrator methods, so we can't introspect it like
    // feedbackd, but the bus can say whether it's installed, and start it if it's not running.
    let started = connection.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "StartServiceByName",
        &(HFD_SERVICE, 0_u32),
    );
    match started {
        Ok(_) => Ok(Some(Hfd { connection, pattern: None })),
        Err(error) => match &error {
            // It's not installed, or the app's sandbox hides it. But before September 2021, Ubuntu Touch started hfd
            // at boot, and the bus couldn't start it, so dbus-daemon answers this even while hfd runs.
            zbus::Error::MethodError(name, ..) if name.as_str() == "org.freedesktop.DBus.Error.ServiceUnknown" => {
                let running = connection
                    .call_method(
                        Some("org.freedesktop.DBus"),
                        "/org/freedesktop/DBus",
                        Some("org.freedesktop.DBus"),
                        "NameHasOwner",
                        &(HFD_SERVICE,),
                    )
                    .and_then(|reply| reply.body().deserialize::<bool>())
                    // E.g., a timeout, which may pass, unlike the bus saying that hfd isn't running.
                    .map_err(|error| Error::Unavailable(format!("couldn't look for hfd-service: {error}")))?;
                Ok(running.then_some(Hfd { connection, pattern: None }))
            }
            zbus::Error::MethodError(name, ..) if name.as_str() == "org.freedesktop.DBus.Error.AccessDenied" => {
                Err(Error::PermissionDenied)
            }
            _ => Err(Error::Unavailable(format!("couldn't start hfd-service: {error}"))),
        },
    }
}

/// Connects to the session bus, and asks feedbackd which interfaces it has.
fn find_feedbackd() -> Result<Feedbackd> {
    let connection = connection::Builder::session()
        .and_then(|builder| builder.method_timeout(METHOD_TIMEOUT).build())
        .map_err(|error| Error::Unavailable(format!("couldn't connect to the session bus: {error}")))?;
    note_executor(&connection);
    // This also asks the bus to start feedbackd if it's installed but not running.
    let introspection = connection
        .call_method(Some(SERVICE), PATH, Some("org.freedesktop.DBus.Introspectable"), "Introspect", &())
        .and_then(|reply| reply.body().deserialize::<String>());
    match introspection {
        Ok(xml) => Ok(Feedbackd {
            connection,
            app_id: app_id(),
            has_haptic: xml.split(['"', '\'']).any(|value| value == HAPTIC_INTERFACE),
            pattern_end: None,
        }),
        Err(error) => Err(match &error {
            // It's not installed, or the app's sandbox hides it.
            zbus::Error::MethodError(name, ..) if name.as_str() == "org.freedesktop.DBus.Error.ServiceUnknown" => {
                Error::Unsupported
            }
            zbus::Error::MethodError(name, ..) if name.as_str() == "org.freedesktop.DBus.Error.AccessDenied" => {
                Error::PermissionDenied
            }
            // Anything else may pass, e.g., a timeout, or the `NameHasNoOwner` that dbus-broker answers
            // when it couldn't start feedbackd.
            _ => Error::Unavailable(format!("couldn't reach feedbackd: {error}")),
        }),
    }
}

/// The app's desktop file id, like the other robius crates use: its Flatpak id, else the desktop file
/// that launched it, else its executable's name, since feedbackd rejects an empty one.
fn app_id() -> String {
    env::var("FLATPAK_ID")
        .ok()
        .filter(|id| !id.is_empty())
        .or_else(launched_desktop_file_id)
        .or_else(|| Some(env::current_exe().ok()?.file_name()?.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "robius-haptics".to_owned())
}

/// The id of the desktop file that GIO launched this process from, unless it launched a parent of ours.
fn launched_desktop_file_id() -> Option<String> {
    let pid: u32 = env::var("GIO_LAUNCHED_DESKTOP_FILE_PID").ok()?.parse().ok()?;
    if pid != std::process::id() {
        return None;
    }
    let path = env::var_os("GIO_LAUNCHED_DESKTOP_FILE")?;
    let id = Path::new(&path).file_name()?.to_str()?.strip_suffix(".desktop")?;
    (!id.is_empty()).then(|| id.to_owned())
}

/// Converts a pattern to feedbackd's steps of (magnitude, milliseconds). Neighboring steps of the same intensity are
/// joined and long steps are split, and it's unsupported only if it still needs more steps than feedbackd plays.
fn haptic_steps(pattern: &[VibrationStep]) -> Result<Vec<(f64, u32)>> {
    let mut joined: Vec<(f64, Duration)> = Vec::new();
    for step in pattern {
        match joined.last_mut() {
            Some((intensity, duration)) if *intensity == step.intensity => {
                *duration = duration.saturating_add(step.duration);
            }
            _ => joined.push((step.intensity, step.duration)),
        }
    }
    // A pause at the end plays nothing, so it's not worth a step.
    if joined.last().is_some_and(|&(intensity, _)| intensity == 0.0) {
        joined.pop();
    }
    // feedbackd counts in whole milliseconds, so we round to the nearest one, but never down to nothing.
    let joined: Vec<(f64, u128)> = joined
        .into_iter()
        .map(|(intensity, duration)| (intensity, ((duration.as_micros() + 500) / 1000).max(1)))
        .collect();
    let count: u128 = joined.iter().map(|&(_, ms)| ms.div_ceil(u128::from(MAX_STEP_MS))).sum();
    if count > MAX_STEPS as u128 {
        return Err(Error::Unsupported);
    }
    let mut steps = Vec::with_capacity(MAX_STEPS);
    for (intensity, mut ms) in joined {
        while ms > 0 {
            let step_ms = ms.min(u128::from(MAX_STEP_MS));
            steps.push((intensity, step_ms as u32));
            ms -= step_ms;
        }
    }
    Ok(steps)
}
