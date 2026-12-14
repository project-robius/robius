mod delegate;

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use delegate::RobiusLocationDelegate as Delegate;
use dispatch2::{run_on_main, DispatchQueue, MainThreadBound};
use objc2::{rc::Retained, runtime::ProtocolObject, MainThreadMarker};
use objc2_core_location::{
    kCLLocationAccuracyBest, kCLLocationAccuracyKilometer, CLAuthorizationStatus, CLLocation,
    CLLocationCoordinate2D, CLLocationManager, CLLocationManagerDelegate,
};
use objc2_foundation::{NSBundle, NSString};

use crate::{Access, Accuracy, Coordinates, Error, Freshness, Handler, Result};

pub(crate) struct Manager {
    /// Only the main thread uses this, and `drop` hands it the last reference too.
    inner: Option<Arc<MainThreadBound<Inner>>>,
}

struct Inner {
    manager: Retained<CLLocationManager>,
    // Held for the manager's lifetime, and kept as the concrete type so we can queue up held requests.
    delegate: Retained<Delegate>,
}

impl Manager {
    pub(crate) fn new<T>(handler: T) -> Result<Self>
    where
        T: Handler,
    {
        // Core Location calls the delegate on the run loop of the thread that made the manager.
        let inner = run_on_main(|mtm| {
            let manager = unsafe { CLLocationManager::new() };
            let delegate = Delegate::new(mtm, handler);
            let protocol: &ProtocolObject<dyn CLLocationManagerDelegate> =
                ProtocolObject::from_ref(&*delegate);
            unsafe { manager.setDelegate(Some(protocol)) };
            MainThreadBound::new(Inner { manager, delegate }, mtm)
        });
        Ok(Self { inner: Some(Arc::new(inner)) })
    }

    pub(crate) fn request_authorization(&self, access: Access, accuracy: Accuracy) -> Result<()> {
        self.on_main(move |inner| {
            // Hint the desired precision; `kCLLocationAccuracyKilometer` matches an approximate request.
            let desired = unsafe {
                match accuracy {
                    Accuracy::Precise => kCLLocationAccuracyBest,
                    Accuracy::Approximate => kCLLocationAccuracyKilometer,
                }
            };
            unsafe { inner.manager.setDesiredAccuracy(desired) };
            match access {
                Access::Foreground => unsafe { inner.manager.requestWhenInUseAuthorization(); },
                Access::Background => unsafe { inner.manager.requestAlwaysAuthorization(); },
            }
        });
        Ok(())
    }

    pub(crate) fn update_once(&self) -> Result<()> {
        self.on_main(|inner| {
            // `requestLocation` won't wait if called before authorization, so while it's undetermined we
            // defer — but only if we can actually prompt; otherwise let `requestLocation` fail now.
            if inner.undetermined() && can_request_location_authorization() {
                inner.delegate.defer_update_once();
            } else {
                inner.delegate.begin_one_shot(&inner.manager); // deliver the cached one first, then refine
                unsafe { inner.manager.requestLocation() };
            }
        });
        Ok(())
    }

    pub(crate) fn start_updates(&self) -> Result<()> {
        self.on_main(|inner| {
            if inner.undetermined() && can_request_location_authorization() {
                inner.delegate.defer_start_updates();
            } else {
                inner.delegate.begin_continuous();
                unsafe { inner.manager.startUpdatingLocation() };
            }
        });
        Ok(())
    }

    pub(crate) fn stop_updates(&self) -> Result<()> {
        self.on_main(|inner| {
            inner.delegate.cancel_deferred_start_updates();
            unsafe { inner.manager.stopUpdatingLocation(); }
        });
        Ok(())
    }

    fn on_main(&self, f: impl FnOnce(&Inner) + Send + 'static) {
        if let Some(inner) = self.inner.clone() {
            on_main(move |mtm| f(inner.get(mtm)));
        }
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        // The main thread releases it, and we don't wait for that, so this can't hang at exit.
        let inner = self.inner.take();
        on_main(move |_| drop(inner));
    }
}

impl Inner {
    fn undetermined(&self) -> bool {
        matches!(
            unsafe { self.manager.authorizationStatus() },
            CLAuthorizationStatus::NotDetermined
        )
    }
}

/// Runs `f` on the main thread: right away if this is it, else once the main queue gets to it.
fn on_main(f: impl FnOnce(MainThreadMarker) + Send + 'static) {
    match MainThreadMarker::new() {
        Some(mtm) => f(mtm),
        None => DispatchQueue::main().exec_async(move || {
            if let Some(mtm) = MainThreadMarker::new() {
                f(mtm);
            }
        }),
    }
}

// Can we actually prompt for location? Only if the app has a usage-description key in its Info.plist.
// A binary run directly (not in a .app) has none, so it can never get authorized.
fn can_request_location_authorization() -> bool {
    let bundle = NSBundle::mainBundle();
    [
        "NSLocationWhenInUseUsageDescription",
        "NSLocationAlwaysAndWhenInUseUsageDescription",
        "NSLocationAlwaysUsageDescription",
    ]
    .iter()
    .any(|key| bundle.objectForInfoDictionaryKey(&NSString::from_str(key)).is_some())
}

pub(crate) struct Location<'a> {
    inner: &'a CLLocation,
    freshness: Freshness,
}

impl<'a> Location<'a> {
    pub(super) fn new(inner: &'a CLLocation, freshness: Freshness) -> Self {
        Self { inner, freshness }
    }
}

impl Location<'_> {
    pub(crate) fn coordinates(&self) -> Result<Coordinates> {
        let CLLocationCoordinate2D {
            latitude,
            longitude,
        } = unsafe { self.inner.coordinate() };

        Ok(Coordinates {
            latitude,
            longitude,
        })
    }

    pub(crate) fn altitude(&self) -> Result<f64> {
        Ok(unsafe { self.inner.altitude() })
    }

    pub(crate) fn bearing(&self) -> Result<f64> {
        Ok(unsafe { self.inner.course() })
    }

    pub(crate) fn speed(&self) -> Result<f64> {
        Ok(unsafe { self.inner.speed() })
    }

    pub(crate) fn time(&self) -> Result<SystemTime> {
        location_time(self.inner).ok_or(Error::Unknown)
    }

    pub(crate) fn freshness(&self) -> Freshness {
        self.freshness
    }
}

/// `CLLocation.timestamp` as a [`SystemTime`].
///
/// It's seconds since the Unix epoch as an `f64`, so it can in principle be negative or nonsense,
/// and `Duration::from_secs_f64` panics on both. Split the sign off and reject the rest.
pub(super) fn location_time(location: &CLLocation) -> Option<SystemTime> {
    let secs = unsafe { location.timestamp().timeIntervalSince1970() };
    let delta = Duration::try_from_secs_f64(secs.abs()).ok()?;
    if secs >= 0.0 {
        SystemTime::UNIX_EPOCH.checked_add(delta)
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(delta)
    }
}

#[cfg(test)]
mod tests {
    // A `cargo test` binary is unpackaged (no Info.plist usage description), like running the app
    // directly — so it must report that it can't prompt, so we error instead of deferring forever.
    #[test]
    fn unpackaged_binary_cannot_request_location() {
        assert!(!super::can_request_location_authorization());
    }
}
