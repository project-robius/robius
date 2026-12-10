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
    let _ = catch_unwind(AssertUnwindSafe(job));
}
