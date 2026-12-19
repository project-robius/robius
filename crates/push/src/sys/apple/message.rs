//! What a push message holds until it drops. On iOS, that's UIKit's completion handler for the
//! push: iOS gives the app about 30 seconds of background time to handle it, and suspends the app
//! once the handler is called. On macOS, apps aren't suspended, so a message only keeps App Nap
//! from slowing the app down.

#[cfg(target_os = "ios")]
pub(super) use ios::*;
#[cfg(target_os = "macos")]
pub(super) use macos::*;

#[cfg(target_os = "ios")]
mod ios {
    use std::{
        ffi::c_void,
        ptr,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        },
        time::Duration,
    };

    use block2::{DynBlock, RcBlock};
    use dispatch2::{
        _dispatch_source_type_timer, dispatch_source_timer_flags_t, DispatchObject, DispatchQoS,
        DispatchQueue, DispatchRetained, DispatchSource, DispatchTime, GlobalQueueIdentifier,
    };
    use objc2_ui_kit::UIBackgroundFetchResult;

    use crate::{
        catch_panic,
        hold::{Expiry, Hold},
        lock,
    };

    /// When a message's `on_expiring` callbacks run, counted from when its time started.
    const EXPIRY_NOTICE: Duration = Duration::from_secs(25);
    /// When a message the app still holds gives its time back anyway, so iOS doesn't count the
    /// app as one that overran it. iOS's limit is 30 seconds.
    const DEADLINE: Duration = Duration::from_secs(28);
    /// A push that arrives this soon after `init` is taken to have launched the app, so its time
    /// started back then.
    const LAUNCH_WINDOW: Duration = Duration::from_secs(10);

    /// UIKit's completion handler for a push, called once every party the push went to is done:
    /// the app's message, and the delegate method that ours took the push over from.
    pub(in super::super) struct FetchCompletion {
        state: Mutex<State>,
    }

    struct State {
        handler: Option<Handler>,
        /// The parties that aren't done yet.
        unfinished: usize,
        has_new_data: bool,
        /// Whether every party that's done so far failed.
        has_only_failed: bool,
    }

    impl FetchCompletion {
        /// Calls `handler` once `parties` parties are done.
        pub(in super::super) fn new(
            handler: &DynBlock<dyn Fn(UIBackgroundFetchResult)>,
            parties: usize,
        ) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(State {
                    handler: Some(Handler(handler.copy())),
                    unfinished: parties,
                    has_new_data: false,
                    has_only_failed: true,
                }),
            })
        }

        /// One party's share, which it finishes with its result.
        pub(in super::super) fn share(self: &Arc<Self>) -> Share {
            Share {
                completion: Arc::clone(self),
                is_finished: AtomicBool::new(false),
            }
        }

        /// A party is done with `result`. Once all are, UIKit hears the combined result: new data
        /// if any party got some, failed if all failed, else no data.
        fn finish_one(&self, result: UIBackgroundFetchResult) {
            let done = {
                let mut state = lock(&self.state);
                state.has_new_data |= result == UIBackgroundFetchResult::NewData;
                state.has_only_failed &= result == UIBackgroundFetchResult::Failed;
                state.unfinished = state.unfinished.saturating_sub(1);
                if state.unfinished > 0 {
                    return;
                }
                let combined = if state.has_new_data {
                    UIBackgroundFetchResult::NewData
                } else if state.has_only_failed {
                    UIBackgroundFetchResult::Failed
                } else {
                    UIBackgroundFetchResult::NoData
                };
                state.handler.take().map(|handler| (handler, combined))
            };
            if let Some((handler, result)) = done {
                // On the main thread, where UIKit made the call.
                DispatchQueue::main().exec_async(move || {
                    let handler = handler;
                    handler.0.call((result,));
                });
            }
        }
    }

    /// UIKit's completion handler.
    struct Handler(RcBlock<dyn Fn(UIBackgroundFetchResult)>);
    // SAFETY: the handler is only called on the main thread, and a block can be released on any
    // thread.
    unsafe impl Send for Handler {}

    /// A party's share of a [`FetchCompletion`]. It's done the first time it finishes, or with no
    /// data when it drops unfinished, as when a delegate lets go of its handler without calling it.
    pub(in super::super) struct Share {
        completion: Arc<FetchCompletion>,
        is_finished: AtomicBool,
    }

    impl Share {
        pub(in super::super) fn finish(&self, result: UIBackgroundFetchResult) {
            if !self.is_finished.swap(true, Ordering::SeqCst) {
                self.completion.finish_one(result);
            }
        }

        fn is_finished(&self) -> bool {
            self.is_finished.load(Ordering::SeqCst)
        }
    }

    impl Drop for Share {
        fn drop(&mut self) {
            self.finish(UIBackgroundFetchResult::NoData);
        }
    }

    /// A block for the delegate method that ours took the push over from, which finishes `share`
    /// with what that method passes it.
    pub(in super::super) fn build_handler_for(
        share: Share,
    ) -> RcBlock<dyn Fn(UIBackgroundFetchResult)> {
        RcBlock::new(move |result| share.finish(result))
    }

    /// The hold for the app's message: dropping it finishes `share` with new data, since the app
    /// had the push to handle. `since_launch` is how long ago the app launched, if the push is
    /// taken to have launched it.
    pub(in super::super) fn build_hold(share: Share, since_launch: Option<Duration>) -> Hold {
        let share = Arc::new(share);
        let spent = since_launch.filter(|spent| *spent < LAUNCH_WINDOW);
        let spent = spent.unwrap_or_default();
        let expiry = Expiry::new();
        run_after(EXPIRY_NOTICE.saturating_sub(spent), {
            let expiry = expiry.clone();
            move || expiry.expire()
        });
        run_after(DEADLINE.saturating_sub(spent), {
            let share = Arc::clone(&share);
            move || {
                if !share.is_finished() {
                    log_warn!(
                        "a push message was still held when iOS's time for it ran out, so the app \
                         gives the time back now"
                    );
                    share.finish(UIBackgroundFetchResult::NewData);
                }
            }
        });
        Hold::new(expiry, move || {
            share.finish(UIBackgroundFetchResult::NewData)
        })
    }

    /// Runs `job` after `delay`, on a background queue. This is a strict timer: `dispatch_after`
    /// may run a job up to a tenth of its delay late, which would take the deadline past 30 s.
    fn run_after(delay: Duration, job: impl FnOnce() + Send + 'static) {
        struct Timer {
            source: DispatchRetained<DispatchSource>,
            job: Box<dyn FnOnce() + Send>,
        }

        extern "C" fn fire(context: *mut c_void) {
            // SAFETY: the context is the timer `run_after` leaked. It fires once, as it's a
            // one-shot timer and is canceled here.
            let timer = unsafe { Box::from_raw(context.cast::<Timer>()) };
            timer.source.cancel();
            catch_panic(timer.job);
        }

        let Ok(when) = DispatchTime::try_from(delay) else {
            log_error!("couldn't set a push message's timer");
            return;
        };
        let queue = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
            DispatchQoS::Default,
        ));
        // SAFETY: a timer source takes no handle, and its mask holds timer flags.
        let source = unsafe {
            DispatchSource::new(
                ptr::addr_of!(_dispatch_source_type_timer).cast_mut(),
                0,
                dispatch_source_timer_flags_t::DISPATCH_TIMER_STRICT.0 as usize,
                Some(&queue),
            )
        };
        let timer = Box::new(Timer {
            source: source.clone(),
            job: Box::new(job),
        });
        // SAFETY: `fire` is the only user of the context.
        unsafe { source.set_context(Box::into_raw(timer).cast()) };
        source.set_event_handler_f(fire);
        source.set_timer(when, DispatchTime::FOREVER.0, 0);
        source.resume();
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use objc2::{rc::Retained, runtime::ProtocolObject};
    use objc2_foundation::{ns_string, NSActivityOptions, NSObjectProtocol, NSProcessInfo};

    use crate::hold::{Expiry, Hold};

    /// The hold for a message: an activity that keeps App Nap from throttling the app, so it can
    /// handle the push while hidden. macOS never takes the time back.
    pub(in super::super) fn build_hold() -> Hold {
        let activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
            NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
            ns_string!("Handling a push message"),
        );
        let activity = Activity(activity);
        Hold::new(Expiry::new(), move || {
            let activity = activity;
            // SAFETY: this is the activity that `beginActivityWithOptions:reason:` returned.
            unsafe { NSProcessInfo::processInfo().endActivity(&activity.0) };
        })
    }

    struct Activity(Retained<ProtocolObject<dyn NSObjectProtocol>>);
    // SAFETY: the token only ever goes back to NSProcessInfo, which any thread may use.
    unsafe impl Send for Activity {}
}
