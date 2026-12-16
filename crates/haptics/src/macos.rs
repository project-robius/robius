//! macOS plays haptic feedback on a Force Touch trackpad, through `NSHapticFeedbackManager`.
//!
//! The user only feels it while a finger is on the trackpad, and only if it's a Force Touch one.
//! macOS has just three patterns, so most types of feedback play the generic one.
//! It can't change their intensity, and it can't vibrate.

use objc2_app_kit::{
    NSHapticFeedbackManager, NSHapticFeedbackPattern, NSHapticFeedbackPerformanceTime, NSHapticFeedbackPerformer,
};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString};
use objc2_io_kit::{
    io_iterator_t, IOIteratorNext, IOObjectRelease, IORegistryEntryCreateCFProperty, IOServiceGetMatchingServices,
    IOServiceMatching,
};

use crate::{Error, Feedback, Result, VibrationStep};

pub(crate) fn perform(feedback: Feedback, _intensity: Option<f64>) -> Result<()> {
    let pattern = match feedback {
        // Apple uses this for dragging something to where it belongs, e.g., to a guide.
        Feedback::Alignment | Feedback::GestureThresholdActivate | Feedback::GestureThresholdDeactivate => {
            NSHapticFeedbackPattern::Alignment
        }
        // Apple uses this for moving between discrete values, e.g., the speeds of a fast-forward button.
        Feedback::LevelChange | Feedback::Selection | Feedback::SegmentFrequentTick | Feedback::TextHandleMove => {
            NSHapticFeedbackPattern::LevelChange
        }
        Feedback::Success
        | Feedback::Warning
        | Feedback::Error
        | Feedback::LightImpact
        | Feedback::MediumImpact
        | Feedback::HeavyImpact
        | Feedback::SoftImpact
        | Feedback::RigidImpact
        | Feedback::LongPress
        | Feedback::GestureStart
        | Feedback::GestureEnd
        | Feedback::DragStart => NSHapticFeedbackPattern::Generic,
        // On a Force Touch trackpad, a click already plays its own haptic, so like Mac apps,
        // pressing or releasing something plays nothing more. Neither does moving the pointer onto something.
        Feedback::ToggleOn
        | Feedback::ToggleOff
        | Feedback::VirtualKey
        | Feedback::VirtualKeyRelease
        | Feedback::KeyboardPress
        | Feedback::KeyboardRelease
        | Feedback::ContextClick
        | Feedback::Hover => return Ok(()),
    };
    NSHapticFeedbackManager::defaultPerformer()
        .performFeedbackPattern_performanceTime(pattern, NSHapticFeedbackPerformanceTime::Now);
    Ok(())
}

pub(crate) fn prepare(_feedback: Feedback) {}

pub(crate) fn vibrate(_pattern: &[VibrationStep]) -> Result<()> {
    Err(Error::Unsupported)
}

/// Feedback is over in an instant, so there's never anything to stop.
pub(crate) fn stop() -> Result<()> {
    Ok(())
}

/// Returns whether a Force Touch trackpad is connected, built in or not.
///
/// Each multitouch device, a Magic Mouse included, is an `AppleMultitouchDevice` in the I/O Registry,
/// and only a Force Touch trackpad's says that its actuator can play haptics, or else that it senses force.
pub(crate) fn is_supported() -> bool {
    // SAFETY: the name is a valid C string.
    let Some(matching) = (unsafe { IOServiceMatching(c"AppleMultitouchDevice".as_ptr()) }) else {
        return false;
    };
    // SAFETY: a mutable dictionary is a dictionary.
    let matching = unsafe { CFRetained::cast_unchecked::<CFDictionary>(matching) };
    let mut iterator: io_iterator_t = 0;
    // SAFETY: 0 is the default main port, this consumes the matching dictionary, and `iterator` can hold the result.
    if unsafe { IOServiceGetMatchingServices(0, Some(matching), &mut iterator) } != 0 {
        return false;
    }
    let (actuation, force) =
        (CFString::from_static_str("ActuationSupported"), CFString::from_static_str("ForceSupported"));
    let mut has_actuator = false;
    while !has_actuator {
        let device = IOIteratorNext(iterator);
        if device == 0 {
            break;
        }
        let says = |key: &CFString| {
            // SAFETY: `device` is a registry entry, the key is a string, and `None` is the default allocator.
            let property = unsafe { IORegistryEntryCreateCFProperty(device, Some(key), None, 0) };
            property.as_deref().and_then(|value| value.downcast_ref::<CFBoolean>()).map(CFBoolean::as_bool)
        };
        has_actuator = says(&actuation).or_else(|| says(&force)).unwrap_or(false);
        IOObjectRelease(device);
    }
    IOObjectRelease(iterator);
    has_actuator
}

/// macOS has its own haptic for every type of feedback that its apps play one for, so it plays no patterns.
pub(crate) fn set_pattern(_feedback: Feedback, _pattern: &[VibrationStep]) -> Result<()> {
    Ok(())
}

pub(crate) fn reset_pattern(_feedback: Feedback) {}
