//! The callback thread, where every app callback and both handlers run, one at a time.

use std::sync::mpsc::Receiver;

use crate::{
    error::build_never_answered_error,
    lazy_thread::{run_caught, LazyThread},
    Result,
};

type Task = Box<dyn FnOnce() + Send>;

static CALLBACK_THREAD: LazyThread<Task> =
    LazyThread::new("robius-notifications-callbacks", run_tasks);

/// An app callback on its way to the callback thread. Dropping it unsent reports an error.
pub(crate) struct Callback<T: Send + 'static>(Option<Box<dyn FnOnce(Result<T>) + Send>>);

impl<T: Send + 'static> Callback<T> {
    pub(crate) fn new(callback: impl FnOnce(Result<T>) + Send + 'static) -> Self {
        Self(Some(Box::new(callback)))
    }

    /// Runs the callback with `result` on the callback thread.
    pub(crate) fn send(mut self, result: Result<T>) {
        if let Some(callback) = self.0.take() {
            run(move || callback(result));
        }
    }
}

impl<T: Send + 'static> Drop for Callback<T> {
    fn drop(&mut self) {
        if let Some(callback) = self.0.take() {
            run(move || callback(Err(build_never_answered_error())));
        }
    }
}

/// Starts the callback thread, so callbacks made from here on can always run.
pub(crate) fn start() -> Result<()> {
    CALLBACK_THREAD.start()
}

/// Runs `task` on the callback thread, after every task queued before it.
pub(crate) fn run(task: impl FnOnce() + Send + 'static) {
    if let Err(error) = CALLBACK_THREAD.send(Box::new(task)) {
        log_error!("couldn't start the notification callback thread: {error}");
    }
}

pub(crate) fn is_callback_thread() -> bool {
    CALLBACK_THREAD.is_current()
}

fn run_tasks(tasks: Receiver<Task>) {
    for task in tasks {
        run_caught(task);
    }
}
