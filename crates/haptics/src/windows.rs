//! Windows plays haptic feedback through `InputHapticsManager`, on the touchpad, mouse, or pen that most recently
//! gave input to the calling thread if it has haptics, so only the thread that gets the window's input can play it.
//! So a call that plays, prepares, or stops feedback from a thread without a visible window runs on the thread of
//! the app's foreground window, or else of its frontmost visible top-level window, and waits for it. If the app has
//! neither, or the call can't be posted to that thread, or that thread exits before running it, the call runs on the
//! thread that made it instead.
//!
//! That API is in Windows 11 24H2 and later once they have the 2026 updates (`UniversalApiContract` 19).
//! The `windows` crate that we use predates it, so this declares the two interfaces that we need.
//! Windows has no haptics for touchscreens, and none of these devices can vibrate for a given time.

use std::{
    cell::{Cell, OnceCell},
    ffi::c_void,
    mem::ManuallyDrop,
    ptr,
};

use windows::Win32::{
    Foundation::{BOOL, HWND, LPARAM},
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::{
        EnumChildWindows, EnumThreadWindows, EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
    },
};
use windows_core::{factory, IInspectable, IInspectable_Vtbl, Interface, RuntimeName, GUID, HRESULT};

use crate::{Error, Feedback, Result, VibrationStep};

pub(crate) fn perform(feedback: Feedback, intensity: Option<f64>) -> Result<()> {
    on_input_thread(|| perform_here(feedback, intensity))
}

fn perform_here(feedback: Feedback, intensity: Option<f64>) -> Result<()> {
    let manager = manager()?;
    let Some((waveform, fallback)) = waveforms(feedback) else { return Ok(()) };
    if let Some(intensity) = intensity.filter(|&intensity| intensity < 1.0) {
        if manager.try_send_with_intensity(waveform, fallback, intensity)? {
            return Ok(());
        }
        // A device that can't change its intensity, like some pens, refuses any but 1.0, so play it at full intensity.
    }
    // Nothing plays if no device gave this thread input recently, if the one that did last has no haptics or lacks
    // both waveforms, or if the user turned off haptic signals, none of which is an error.
    manager.try_send(waveform, fallback)?;
    Ok(())
}

pub(crate) fn prepare(_feedback: Feedback) {
    // Chromium found that the first lookup of a thread's device finds none while Windows sets it up, so it looks
    // the device up ahead of time, as this does, in case the first feedback would find none too.
    on_input_thread(|| {
        if let Ok(manager) = manager() {
            manager.look_up_device();
        }
    });
}

pub(crate) fn vibrate(_pattern: &[VibrationStep]) -> Result<()> {
    // Touchpads and mice can't play continuous waveforms, and pens only play them as inking textures
    // when they choose to, e.g., while touching the screen.
    Err(Error::Unsupported)
}

pub(crate) fn stop() -> Result<()> {
    on_input_thread(|| {
        // `false` means that nothing was playing or that it couldn't be stopped: Windows doesn't say which.
        manager()?.try_stop_feedback()?;
        Ok(())
    })
}

/// Runs `f` on this thread if it has a visible window. Otherwise, this runs it on the thread of the app's foreground
/// window, or else of its frontmost visible top-level window, and waits for it, or runs it here if the app has neither,
/// if it can't be posted to that thread, or if that thread exits before running it.
fn on_input_thread<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    if has_visible_window() {
        f()
    } else {
        robius_common::windows::run_on_ui_thread(|_| f())
    }
}

/// Returns whether the calling thread has a visible window: a top-level one, or a child of a visible top-level window,
/// which another thread, or another app, may own.
fn has_visible_window() -> bool {
    // SAFETY: This has no preconditions.
    let search = Search { thread: unsafe { GetCurrentThreadId() }, found: Cell::new(false) };
    let data = LPARAM(&search as *const Search as isize);
    // SAFETY: The callbacks match `WNDENUMPROC`, and they only use `search` during these calls, which it outlives.
    unsafe {
        let _ = EnumThreadWindows(search.thread, Some(find_visible), data);
        if !search.found.get() {
            let _ = EnumWindows(Some(search_visible_window), data);
        }
    }
    search.found.get()
}

/// The thread whose visible window `has_visible_window` looks for, and whether it found one.
struct Search {
    thread: u32,
    found: Cell<bool>,
}

/// Notes whether one of the thread's top-level windows is visible. Returning `FALSE` stops at the first that is.
unsafe extern "system" fn find_visible(window: HWND, data: LPARAM) -> BOOL {
    // SAFETY: `has_visible_window` passes its search, which outlives the enumeration.
    let search = unsafe { &*(data.0 as *const Search) };
    // SAFETY: Windows passes one of its windows.
    search.found.set(unsafe { IsWindowVisible(window) }.as_bool());
    BOOL::from(!search.found.get())
}

/// Looks for a visible window of the thread among the children of a top-level window, unless that window is hidden,
/// which hides its children too.
unsafe extern "system" fn search_visible_window(window: HWND, data: LPARAM) -> BOOL {
    // SAFETY: `has_visible_window` passes its search, which outlives the enumeration.
    let search = unsafe { &*(data.0 as *const Search) };
    // SAFETY: Windows passes one of its windows.
    if unsafe { IsWindowVisible(window) }.as_bool() {
        // SAFETY: The callback matches `WNDENUMPROC`, and it only uses the search during this call.
        let _ = unsafe { EnumChildWindows(window, Some(find_own_visible_child), data) };
    }
    BOOL::from(!search.found.get())
}

/// Notes whether a child window is the thread's own and visible. Returning `FALSE` stops at the first that is.
unsafe extern "system" fn find_own_visible_child(window: HWND, data: LPARAM) -> BOOL {
    // SAFETY: `has_visible_window` passes its search, which outlives the enumeration.
    let search = unsafe { &*(data.0 as *const Search) };
    // SAFETY: Windows passes one of its windows.
    let found = unsafe { GetWindowThreadProcessId(window, None) == search.thread && IsWindowVisible(window).as_bool() };
    search.found.set(found);
    BOOL::from(!found)
}

pub(crate) fn is_supported() -> bool {
    statics().is_ok_and(|statics| {
        statics.is_supported().unwrap_or(false) && statics.is_haptic_device_present().unwrap_or(false)
    })
}

/// Windows has its own haptic for every type of feedback that its apps play one for, so it plays no patterns.
pub(crate) fn set_pattern(_feedback: Feedback, _pattern: &[VibrationStep]) -> Result<()> {
    Ok(())
}

pub(crate) fn reset_pattern(_feedback: Feedback) {}

// Waveforms are usages of the HID haptics page, which is where `KnownSimpleHapticsControllerWaveforms` gets them.
const CLICK: u16 = 0x1003;
const HOVER: u16 = 0x1008;
const SUCCESS: u16 = 0x1009;
const ERROR: u16 = 0x100A;
const COLLIDE: u16 = 0x1012;
const ALIGN: u16 = 0x1013;
const STEP: u16 = 0x1014;
const GROW: u16 = 0x1015;
/// As a fallback, Windows plays the device's default instead: `Hover` on touchpads and mice, `Click` on pens.
const DEVICE_DEFAULT: u16 = 0;

/// The waveform to play for a type of feedback, and the fallback to play if the device lacks it,
/// or `None` if Windows plays nothing for it.
///
/// Touchpads and mice must have every waveform used here but `Click`, which only some mice have,
/// and `Success` and `Error`, which some touchpads lack. Pens only must have `Click`.
fn waveforms(feedback: Feedback) -> Option<(u16, u16)> {
    let waveforms = match feedback {
        Feedback::Success => (SUCCESS, DEVICE_DEFAULT),
        // Windows has no waveform for warnings, which are closer to errors than to successes.
        Feedback::Warning | Feedback::Error => (ERROR, DEVICE_DEFAULT),
        // Microsoft describes `Hover` as a light pulse, `Click` as medium, `Step` as firm, `Collide` as soft,
        // and `Align` as sharp. A long press gets a firm one, as on other platforms.
        Feedback::LightImpact => (HOVER, DEVICE_DEFAULT),
        Feedback::MediumImpact => (CLICK, DEVICE_DEFAULT),
        Feedback::HeavyImpact | Feedback::LongPress => (STEP, DEVICE_DEFAULT),
        Feedback::SoftImpact => (COLLIDE, DEVICE_DEFAULT),
        // `Align` is also Microsoft's pulse for snapping to a guide.
        Feedback::RigidImpact | Feedback::Alignment => (ALIGN, DEVICE_DEFAULT),
        // `Step` is Microsoft's pulse for discrete changes, like a slider's ticks, and a switch's state is one too.
        Feedback::Selection | Feedback::LevelChange | Feedback::ToggleOn | Feedback::ToggleOff => {
            (STEP, DEVICE_DEFAULT)
        }
        // The light pulse suits cues that come often or that mean little by themselves.
        Feedback::SegmentFrequentTick | Feedback::TextHandleMove | Feedback::GestureStart | Feedback::GestureEnd => {
            (HOVER, DEVICE_DEFAULT)
        }
        // Touchpads can't play `Click`, since pressing them already feels like a click, as pressing a mouse
        // button does, so nothing plays in its place. `Press` would play there, but it feels like that click too.
        Feedback::VirtualKey | Feedback::KeyboardPress | Feedback::ContextClick => (CLICK, CLICK),
        // `Click` stands for the whole click, so nothing more plays when the button is released.
        Feedback::VirtualKeyRelease | Feedback::KeyboardRelease => return None,
        // Microsoft's example for `Collide` is dragging a window to the screen's edge, where releasing it snaps it.
        Feedback::GestureThresholdActivate | Feedback::GestureThresholdDeactivate => (COLLIDE, DEVICE_DEFAULT),
        // `Grow` is Microsoft's pulse for motion and transitions.
        Feedback::DragStart => (GROW, DEVICE_DEFAULT),
        // A pen's default would feel like a click rather than a hover.
        Feedback::Hover => (HOVER, HOVER),
    };
    Some(waveforms)
}

thread_local! {
    /// The class's statics, or `Error::Unsupported` if this Windows lacks them. They're kept because activating
    /// them reads the registry and loads a DLL, or on older Windows, searches for DLLs that don't exist.
    /// Feedback only plays on the thread that gets input, usually just one, so they're kept per thread.
    /// Like the `windows` crate's own cache of them, they're never released: the thread may exit after the app
    /// uninitialized COM, and releasing them then could call into an unloaded DLL.
    // Rust 1.77 can't compile a `const` initializer here, since this crate forbids `unsafe_op_in_unsafe_fn`.
    #[allow(clippy::missing_const_for_thread_local)]
    static STATICS: ManuallyDrop<OnceCell<Result<IInputHapticsManagerStatics>>> = ManuallyDrop::new(OnceCell::new());
}

/// Gets the class's statics, activating them the first time on this thread.
fn statics() -> Result<IInputHapticsManagerStatics> {
    STATICS
        .try_with(|statics| {
            if let Some(statics) = statics.get() {
                return statics.clone();
            }
            let activated = activate();
            // Other errors may not last, so the next call tries again.
            if matches!(activated, Ok(_) | Err(Error::Unsupported)) {
                let _ = statics.set(activated.clone());
            }
            activated
        })
        .unwrap_or_else(|_| Err(Error::Unavailable("the calling thread is exiting".to_owned())))
}

fn activate() -> Result<IInputHapticsManagerStatics> {
    factory::<InputHapticsManager, IInputHapticsManagerStatics>().map_err(|error| match error.code() {
        // This Windows lacks the class, or this version of it.
        REGDB_E_CLASSNOTREG | E_NOINTERFACE => Error::Unsupported,
        _ => unavailable(error),
    })
}

/// Gets this thread's manager, which plays feedback on the device that most recently gave this thread input.
fn manager() -> Result<IInputHapticsManager> {
    let statics = statics()?;
    // Windows can have the class without supporting it, so Microsoft's samples check this before using a manager.
    if !statics.is_supported()? {
        return Err(Error::Unsupported);
    }
    statics.get_for_current_thread()
}

fn unavailable(error: windows_core::Error) -> Error {
    Error::Unavailable(error.to_string())
}

const REGDB_E_CLASSNOTREG: HRESULT = HRESULT(0x8004_0154_u32 as i32);
const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);

/// The `InputHapticsManager` runtime class, only named to activate its statics.
enum InputHapticsManager {}

impl RuntimeName for InputHapticsManager {
    const NAME: &'static str = "Windows.Devices.Haptics.InputHapticsManager";
}

/// The `IInputHapticsManagerStatics` interface, which has the class's static methods.
#[repr(transparent)]
#[derive(Clone)]
struct IInputHapticsManagerStatics(IInspectable);

// SAFETY: It's `#[repr(transparent)]` over an interface pointer, and its IID and vtable are the ones in
// Windows' metadata, as windows-bindgen 0.104 generates them.
unsafe impl Interface for IInputHapticsManagerStatics {
    type Vtable = IInputHapticsManagerStaticsVtbl;
    const IID: GUID = GUID::from_u128(0x7bb40f77_e187_5322_844e_aa58223c281a);
}

/// The start of the statics' vtable, up to the last method that we call.
#[repr(C)]
struct IInputHapticsManagerStaticsVtbl {
    _base: IInspectable_Vtbl,
    is_supported: unsafe extern "system" fn(this: *mut c_void, result: *mut bool) -> HRESULT,
    is_haptic_device_present: unsafe extern "system" fn(this: *mut c_void, result: *mut bool) -> HRESULT,
    get_for_current_thread: unsafe extern "system" fn(this: *mut c_void, result: *mut *mut c_void) -> HRESULT,
}

impl IInputHapticsManagerStatics {
    /// Whether this Windows supports `InputHapticsManager`.
    fn is_supported(&self) -> Result<bool> {
        let mut supported = false;
        // SAFETY: `self` is a live interface with this method, and `supported` can be written.
        unsafe { (self.vtable().is_supported)(self.as_raw(), &mut supported) }.map(|| supported).map_err(unavailable)
    }

    /// Whether a haptic device is connected, whichever device gave input last.
    fn is_haptic_device_present(&self) -> Result<bool> {
        let mut present = false;
        // SAFETY: `self` is a live interface with this method, and `present` can be written.
        unsafe { (self.vtable().is_haptic_device_present)(self.as_raw(), &mut present) }
            .map(|| present)
            .map_err(unavailable)
    }

    /// Gets the calling thread's manager, which is the same one each time.
    fn get_for_current_thread(&self) -> Result<IInputHapticsManager> {
        let mut manager = ptr::null_mut();
        // SAFETY: `self` is a live interface with this method, and `manager` can be written.
        unsafe { (self.vtable().get_for_current_thread)(self.as_raw(), &mut manager) }.ok().map_err(unavailable)?;
        if manager.is_null() {
            return Err(Error::Unavailable("Windows returned no haptics manager for this thread".to_owned()));
        }
        // SAFETY: The method succeeded, so `manager` is a reference to an `IInputHapticsManager` that we now own.
        Ok(unsafe { IInputHapticsManager::from_raw(manager) })
    }
}

/// The `IInputHapticsManager` interface, the class's instance methods.
#[repr(transparent)]
#[derive(Clone)]
struct IInputHapticsManager(IInspectable);

// SAFETY: It's `#[repr(transparent)]` over an interface pointer, and its IID and vtable are the ones in
// Windows' metadata, as windows-bindgen 0.104 generates them.
unsafe impl Interface for IInputHapticsManager {
    type Vtable = IInputHapticsManagerVtbl;
    const IID: GUID = GUID::from_u128(0x040e91df_bb3a_507c_9e25_a2d2c685b2e5);
}

/// The start of the manager's vtable, up to the last method that we call.
#[repr(C)]
struct IInputHapticsManagerVtbl {
    _base: IInspectable_Vtbl,
    _thread_id: unsafe extern "system" fn(this: *mut c_void, result: *mut u32) -> HRESULT,
    /// Returns a `HapticDeviceType`.
    _current_haptics_controller_device_type: unsafe extern "system" fn(this: *mut c_void, result: *mut i32) -> HRESULT,
    current_haptics_controller: unsafe extern "system" fn(this: *mut c_void, result: *mut *mut c_void) -> HRESULT,
    try_send_haptic_waveform:
        unsafe extern "system" fn(this: *mut c_void, waveform: u16, fallback: u16, result: *mut bool) -> HRESULT,
    try_send_haptic_waveform_with_intensity: unsafe extern "system" fn(
        this: *mut c_void,
        waveform: u16,
        fallback: u16,
        intensity: f64,
        result: *mut bool,
    ) -> HRESULT,
    /// Takes a `TimeSpan`, in units of 100 nanoseconds.
    _try_send_haptic_waveform_for_duration: unsafe extern "system" fn(
        this: *mut c_void,
        waveform: u16,
        fallback: u16,
        intensity: f64,
        duration: i64,
        result: *mut bool,
    ) -> HRESULT,
    /// Takes a `TimeSpan`, in units of 100 nanoseconds.
    _try_send_haptic_waveform_for_play_count: unsafe extern "system" fn(
        this: *mut c_void,
        waveform: u16,
        fallback: u16,
        intensity: f64,
        play_count: i32,
        replay_pause_interval: i64,
        result: *mut bool,
    ) -> HRESULT,
    try_stop_feedback: unsafe extern "system" fn(this: *mut c_void, result: *mut bool) -> HRESULT,
}

impl IInputHapticsManager {
    /// Looks up the device that most recently gave this thread input, and discards it.
    fn look_up_device(&self) {
        let mut controller = ptr::null_mut();
        // SAFETY: `self` is a live interface with this method, and `controller` can be written.
        let found = unsafe { (self.vtable().current_haptics_controller)(self.as_raw(), &mut controller) };
        if found.is_ok() && !controller.is_null() {
            // SAFETY: The method succeeded, so `controller` is a reference to a `SimpleHapticsController`
            // that we now own, and dropping it releases it.
            drop(unsafe { IInspectable::from_raw(controller) });
        }
    }

    /// Plays a waveform, or its fallback if the device lacks it, and returns whether it played.
    fn try_send(&self, waveform: u16, fallback: u16) -> Result<bool> {
        let mut sent = false;
        // SAFETY: `self` is a live interface with this method, and `sent` can be written.
        unsafe { (self.vtable().try_send_haptic_waveform)(self.as_raw(), waveform, fallback, &mut sent) }
            .map(|| sent)
            .map_err(unavailable)
    }

    /// Like `try_send`, but at an intensity from 0.0 to 1.0, which some devices can't change.
    fn try_send_with_intensity(&self, waveform: u16, fallback: u16, intensity: f64) -> Result<bool> {
        let mut sent = false;
        // SAFETY: `self` is a live interface with this method, and `sent` can be written.
        unsafe {
            (self.vtable().try_send_haptic_waveform_with_intensity)(
                self.as_raw(),
                waveform,
                fallback,
                intensity,
                &mut sent,
            )
        }
        .map(|| sent)
        .map_err(unavailable)
    }

    /// Stops the feedback that the device that this manager last played on is still playing.
    fn try_stop_feedback(&self) -> Result<bool> {
        let mut stopped = false;
        // SAFETY: `self` is a live interface with this method, and `stopped` can be written.
        unsafe { (self.vtable().try_stop_feedback)(self.as_raw(), &mut stopped) }.map(|| stopped).map_err(unavailable)
    }
}
