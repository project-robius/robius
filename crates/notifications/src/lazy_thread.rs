//! A named thread that starts the first time something is sent to it, and then runs for good.

use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        mpsc::{self, Receiver, Sender},
        Mutex, OnceLock,
    },
    thread::{self, ThreadId},
};

use crate::{lock, Error, Result};

pub(crate) struct LazyThread<T> {
    name: &'static str,
    /// What the thread runs, with the receiving end of its queue.
    run: fn(Receiver<T>),
    sender: Mutex<Option<Sender<T>>>,
    id: OnceLock<ThreadId>,
}

impl<T: Send + 'static> LazyThread<T> {
    pub(crate) const fn new(name: &'static str, run: fn(Receiver<T>)) -> Self {
        Self {
            name,
            run,
            sender: Mutex::new(None),
            id: OnceLock::new(),
        }
    }

    /// Starts the thread if it isn't running yet.
    pub(crate) fn start(&self) -> Result<()> {
        self.get_or_create_sender().map(drop)
    }

    /// Sends `message` to the thread, starting it first if needed.
    pub(crate) fn send(&self, message: T) -> Result<()> {
        // The thread never exits, so its queue never closes.
        let _ = self.get_or_create_sender()?.send(message);
        Ok(())
    }

    pub(crate) fn is_running(&self) -> bool {
        lock(&self.sender).is_some()
    }

    pub(crate) fn is_current(&self) -> bool {
        self.id.get() == Some(&thread::current().id())
    }

    fn get_or_create_sender(&self) -> Result<Sender<T>> {
        let mut sender = lock(&self.sender);
        if let Some(sender) = &*sender {
            return Ok(sender.clone());
        }
        let (new_sender, receiver) = mpsc::channel();
        let run = self.run;
        let thread = thread::Builder::new()
            .name(self.name.to_owned())
            .spawn(move || run(receiver))
            .map_err(Error::Io)?;
        // Set before anything can be sent, so the thread's first message already sees it.
        let _ = self.id.set(thread.thread().id());
        *sender = Some(new_sender.clone());
        Ok(new_sender)
    }
}

/// Runs `job`, so a panic inside it can't take down the thread and every later job with it.
pub(crate) fn run_caught(job: impl FnOnce()) {
    catch_panic(job);
}

/// Runs `job` and returns its result, or `None` if it panicked. A panic from dropping that
/// panic's payload is caught too, and its own payload is leaked, so this can't recurse.
pub(crate) fn catch_panic<R>(job: impl FnOnce() -> R) -> Option<R> {
    match catch_unwind(AssertUnwindSafe(job)) {
        Ok(value) => Some(value),
        Err(payload) => {
            if let Err(nested) = catch_unwind(AssertUnwindSafe(move || drop(payload))) {
                std::mem::forget(nested);
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{panic::panic_any, time::Duration};

    use super::*;

    type Job = Box<dyn FnOnce() + Send>;

    /// A panic payload that panics again when it's dropped.
    struct PanicsWhenDropped;

    impl Drop for PanicsWhenDropped {
        fn drop(&mut self) {
            panic!("dropped a panic payload");
        }
    }

    fn run_jobs(jobs: Receiver<Job>) {
        for job in jobs {
            run_caught(job);
        }
    }

    #[test]
    fn catch_panic_contains_a_payload_that_panics_when_dropped() {
        assert_eq!(catch_panic(|| 7), Some(7));
        assert_eq!(catch_panic(|| panic_any(PanicsWhenDropped)), None::<()>);
    }

    #[test]
    fn thread_survives_a_payload_that_panics_when_dropped() {
        // Its own thread, so the crate's threads that other tests use are left alone.
        static THREAD: LazyThread<Job> = LazyThread::new("lazy-thread-test", run_jobs);

        THREAD
            .send(Box::new(|| panic_any(PanicsWhenDropped)))
            .unwrap();
        let (done, finished) = mpsc::channel();
        THREAD
            .send(Box::new(move || {
                let _ = done.send(());
            }))
            .unwrap();
        assert_eq!(finished.recv_timeout(Duration::from_secs(10)), Ok(()));
    }
}
