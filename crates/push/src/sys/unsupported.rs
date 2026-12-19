//! The backend for platforms without push, and the reference for what every backend has.
//!
//! Core calls these only where `SUPPORTED` is true, and all but `init` only after `init`
//! succeeded. Any thread may call them, and calls may overlap. A backend reports what the push
//! service does through `crate::emit`, from any thread, but not from inside these calls while it
//! holds a lock that the app's handler could need (the handler may call back into the crate).
//! Each message, new endpoint and unregistration it emits carries a `Hold` for the time the OS
//! gave the process for it, so the app keeps the process running until it drops the hold (or the
//! message). Events the OS gave no time for carry `Hold::none()`.

use crate::{Error, Provider, RegisterOptions, Registration, Result};

/// Whether this platform has a push backend at all. Where it's false, every call fails with
/// `Error::Unsupported` without reaching the backend.
pub(crate) const SUPPORTED: bool = false;

/// Starts listening for the push service's events, as early in the process as the app can, since
/// the OS may have started it for one. `app_id` is the app's reverse-DNS id, as the app passed
/// it. Runs once per process unless it fails: core calls it again for the app's next `init` then.
pub(crate) fn init(_app_id: &str) -> Result<()> {
    Err(Error::Unsupported)
}

/// The providers usable now, the default first. Saved registrations whose provider is gone get
/// `PushEvent::Unregistered` here, where the backend can tell.
pub(crate) fn get_providers() -> Result<Vec<Provider>> {
    Err(Error::Unsupported)
}

/// Registers or refreshes `instance` with `options.provider` (or the default provider), and
/// emits `PushEvent::NewEndpoint` once the provider gives the endpoint, or right away from the
/// saved state if one is known. Errors the call can tell right away are returned; later ones
/// arrive as `PushEvent::RegistrationFailed`. Registering with another provider than the saved
/// one unregisters from the old one. Core cut `options.description` to at most 100 bytes.
pub(crate) fn register(_instance: &str, _options: RegisterOptions) -> Result<()> {
    Err(Error::Unsupported)
}

/// Unregisters `instance` from its provider and forgets it. An instance that isn't registered is
/// no error.
pub(crate) fn unregister(_instance: &str) -> Result<()> {
    Err(Error::Unsupported)
}

/// The saved registration for `instance`, if any.
pub(crate) fn get_registration(_instance: &str) -> Option<Registration> {
    None
}
