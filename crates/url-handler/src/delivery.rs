//! The app's handler, and the URLs that wait for it.

use std::{collections::VecDeque, mem, sync::Arc, sync::Mutex};

use crate::{catch_panic, lock, OpenedUrl};

type Handler = Arc<dyn Fn(OpenedUrl) + Send + Sync>;
type WakeHandler = Arc<dyn Fn() + Send + Sync>;

struct Delivery {
    handler: Option<Handler>,
    wake_handler: Option<WakeHandler>,
    /// URLs that came before the handler, or while `set_handler` passes it the earlier ones, in
    /// the order they came.
    waiting: VecDeque<OpenedUrl>,
    /// Set while `set_handler` passes on the waiting URLs, so a new one waits its turn.
    is_passing_waiting: bool,
}

static DELIVERY: Mutex<Delivery> = Mutex::new(Delivery {
    handler: None,
    wake_handler: None,
    waiting: VecDeque::new(),
    is_passing_waiting: false,
});

/// Sets the handler that gets each URL the OS opens in the app, replacing any earlier one.
///
/// The URLs that came before it go to it right away, on this thread, in the order they came, so
/// an app can set it once its UI exists (Makepad: at `Event::Startup`, as `Cx::post_action` drops
/// actions posted before it). Later ones go to it on the thread they arrive on: the main thread
/// on Apple platforms and Android, and on Windows and Linux a thread of this crate's, which later
/// launches wait on. So keep it quick and don't block it, e.g. by posting the URL to your UI's
/// event loop. A panic in it is caught, and the URL is dropped.
///
/// See [`set_wake_handler`] for a process that may start without a UI.
pub fn set_handler(handler: impl Fn(OpenedUrl) + Send + Sync + 'static) {
    let handler: Handler = Arc::new(handler);
    let mut delivery = lock(&DELIVERY);
    delivery.handler = Some(handler.clone());
    if delivery.is_passing_waiting {
        // The other call passes on the waiting URLs, now to this handler.
        return;
    }
    delivery.is_passing_waiting = true;
    loop {
        let waiting = mem::take(&mut delivery.waiting);
        if waiting.is_empty() {
            delivery.is_passing_waiting = false;
            return;
        }
        let handler = delivery.handler.clone().unwrap_or_else(|| handler.clone());
        drop(delivery);
        for url in waiting {
            call(&handler, url);
        }
        delivery = lock(&DELIVERY);
    }
}

/// Sets a function that runs whenever a URL arrives and has to wait, as no handler is set yet,
/// replacing any earlier one.
///
/// An app that sets its handler only once its UI exists uses it to bring that UI up, e.g. in a
/// process that the OS started in the background without one (Makepad: `Cx::request_ui`). It runs
/// on the thread the URL arrives on, and right away for URLs that already wait, so keep it quick.
pub fn set_wake_handler(wake_handler: impl Fn() + Send + Sync + 'static) {
    let wake_handler: WakeHandler = Arc::new(wake_handler);
    let mut delivery = lock(&DELIVERY);
    delivery.wake_handler = Some(wake_handler.clone());
    let has_waiting = delivery.handler.is_none() && !delivery.waiting.is_empty();
    drop(delivery);
    if has_waiting {
        wake(&wake_handler);
    }
}

/// Passes `url` to the app's handler, or keeps it until there is one.
pub(crate) fn deliver(url: OpenedUrl) {
    let mut delivery = lock(&DELIVERY);
    let handler = match &delivery.handler {
        Some(handler) if !delivery.is_passing_waiting => handler.clone(),
        Some(_) => {
            delivery.waiting.push_back(url);
            return;
        }
        None => {
            delivery.waiting.push_back(url);
            let wake_handler = delivery.wake_handler.clone();
            drop(delivery);
            if let Some(wake_handler) = wake_handler {
                wake(&wake_handler);
            }
            return;
        }
    };
    drop(delivery);
    call(&handler, url);
}

fn wake(wake_handler: &WakeHandler) {
    if catch_panic(|| wake_handler()).is_none() {
        log_error!("the app's URL wake handler panicked");
    }
}

fn call(handler: &Handler, url: OpenedUrl) {
    if catch_panic(|| handler(url)).is_none() {
        log_error!("the app's URL handler panicked, so its URL was dropped");
    }
}
