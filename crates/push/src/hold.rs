//! The time the OS gives the app to handle a push event, which a `Hold` keeps until it drops.

use std::{
    fmt,
    sync::{Arc, Mutex},
};

use crate::{catch_panic, lock};

type Callback = Box<dyn FnOnce() + Send>;

/// Where a hold's time stands.
enum State {
    /// The time hasn't run out. These run if the OS takes it back before the hold drops.
    Running(Vec<Callback>),
    /// The OS is taking the time back.
    Expiring,
    /// The hold dropped.
    Released,
}

/// How a backend tells a hold that the OS is about to take its time back. Make one per hold,
/// hand clones to whatever learns of the expiry (an OS callback, a timer), and pass it to
/// [`Hold::new`].
#[derive(Clone)]
pub(crate) struct Expiry(Arc<Mutex<State>>);

impl Expiry {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(State::Running(Vec::new()))))
    }

    /// Runs the hold's `on_expiring` callbacks on this thread, unless it already expired or dropped.
    /// Later callbacks run as soon as they're added.
    #[cfg_attr(not(any(target_os = "android", target_os = "ios")), allow(dead_code))]
    pub(crate) fn expire(&self) {
        let callbacks = {
            let mut state = lock(&self.0);
            match &mut *state {
                State::Running(callbacks) => {
                    let callbacks = std::mem::take(callbacks);
                    *state = State::Expiring;
                    callbacks
                }
                State::Expiring | State::Released => return,
            }
        };
        for callback in callbacks {
            run_callback(callback);
        }
    }

    pub(crate) fn is_expiring(&self) -> bool {
        matches!(*lock(&self.0), State::Expiring)
    }
}

impl Default for Expiry {
    fn default() -> Self {
        Self::new()
    }
}

/// The time the OS gave the app to handle a push event, e.g. when it started the app's process
/// for one. Dropping it lets the OS reclaim the process, so keep it until the event's work is
/// done, and stop early if [`on_expiring`](Self::on_expiring) says the time is up. An event that
/// came with no such time has a hold that keeps nothing.
pub struct Hold {
    expiry: Expiry,
    /// Gives the time back, e.g. drops Android's keep-alive or calls Apple's completion handler.
    release: Mutex<Option<Callback>>,
}

impl Hold {
    /// A hold that runs `release` when it drops. `expiry` must be new, and only this hold's.
    #[cfg_attr(
        not(any(target_os = "android", target_os = "ios", target_os = "macos")),
        allow(dead_code)
    )]
    pub(crate) fn new(expiry: Expiry, release: impl FnOnce() + Send + 'static) -> Self {
        Self {
            expiry,
            release: Mutex::new(Some(Box::new(release))),
        }
    }

    /// A hold with nothing to give back, for an event the OS gave no time for.
    pub(crate) fn none() -> Self {
        Self {
            expiry: Expiry::new(),
            release: Mutex::new(None),
        }
    }

    /// Runs `f` once if the OS is about to take the time back before this hold drops (on some
    /// thread; right away if that already happened).
    pub fn on_expiring(&self, f: impl FnOnce() + Send + 'static) {
        let mut state = lock(&self.expiry.0);
        match &mut *state {
            State::Running(callbacks) => callbacks.push(Box::new(f)),
            State::Expiring | State::Released => {
                drop(state);
                run_callback(Box::new(f));
            }
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        // Callbacks for an expiry that never came are dropped without running, outside the lock.
        let unused = std::mem::replace(&mut *lock(&self.expiry.0), State::Released);
        drop(unused);
        let release = self
            .release
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(release) = release {
            if catch_panic(release).is_none() {
                log_error!("giving back the time for a push event panicked");
            }
        }
    }
}

impl fmt::Debug for Hold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hold")
            .field("is_expiring", &self.expiry.is_expiring())
            .finish_non_exhaustive()
    }
}

fn run_callback(callback: Callback) {
    if catch_panic(callback).is_none() {
        log_error!("a push event's on_expiring callback panicked");
    }
}
