//! Platforms that have no haptics API that this crate supports, e.g., the web or OpenHarmony.

use crate::{Error, Feedback, Result, VibrationStep};

pub(crate) fn perform(_feedback: Feedback, _intensity: Option<f64>) -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn prepare(_feedback: Feedback) {}

pub(crate) fn vibrate(_pattern: &[VibrationStep]) -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn stop() -> Result<()> {
    Err(Error::Unsupported)
}

pub(crate) fn is_supported() -> bool {
    false
}

/// Nothing plays here, so a pattern changes nothing.
pub(crate) fn set_pattern(_feedback: Feedback, _pattern: &[VibrationStep]) -> Result<()> {
    Ok(())
}

pub(crate) fn reset_pattern(_feedback: Feedback) {}
