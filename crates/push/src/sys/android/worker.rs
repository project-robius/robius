//! The thread that does the backend's work in order: the intents that arrive, the broadcasts and
//! Google Play services requests the API calls queue, and the events for the app's handler.

use std::{
    sync::{
        mpsc::{self, Receiver, Sender},
        Mutex,
    },
    thread,
};

use crate::{catch_panic, lock};

type Job = Box<dyn FnOnce() + Send>;

/// Started by the first job.
static SENDER: Mutex<Option<Sender<Job>>> = Mutex::new(None);

/// Runs `job` on the worker after the jobs before it.
pub(super) fn submit(job: impl FnOnce() + Send + 'static) {
    let job: Job = Box::new(job);
    let mut sender = lock(&SENDER);
    let job = match sender.as_ref() {
        Some(sender) => match sender.send(job) {
            Ok(()) => return,
            // The thread died, so a new one takes over.
            Err(mpsc::SendError(job)) => job,
        },
        None => job,
    };
    let (new_sender, jobs) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("robius-push".into())
        .spawn(move || run(jobs));
    match spawned {
        Ok(_) => {
            // The thread holds the receiver, so this can't fail.
            let _ = new_sender.send(job);
            *sender = Some(new_sender);
        }
        Err(error) => {
            log_error!("couldn't start the push thread, so a push job was dropped: {error}")
        }
    }
}

fn run(jobs: Receiver<Job>) {
    for job in jobs {
        if catch_panic(job).is_none() {
            log_error!("a push job panicked");
        }
    }
}
