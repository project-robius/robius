//! The OS thread, where every OS call happens, in the order the app made them, except that a
//! progress update can merge into an earlier one for the same showing, and is dropped if its id
//! is shown again or cancelled first.

use std::{
    cmp::Ordering,
    collections::BinaryHeap,
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

use crate::{
    callback::{self, Callback},
    lazy_thread::{run_caught, LazyThread},
    sys, Result,
};

type Job = Box<dyn FnOnce() + Send>;

enum Message {
    Run(Job),
    RunAt(Instant, Job),
}

static OS_THREAD: LazyThread<Message> = LazyThread::new("robius-notifications-os", run_jobs);

/// Queues `job` on the OS thread after every job queued before it; safe from any thread.
pub(crate) fn submit(job: impl FnOnce() + Send + 'static) {
    if let Err(error) = queue(job) {
        log_error!("couldn't start the notification OS thread: {error}");
    }
}

/// Like [`submit`], but tells the caller if the OS thread couldn't start.
pub(crate) fn queue(job: impl FnOnce() + Send + 'static) -> Result<()> {
    OS_THREAD.send(Message::Run(Box::new(job)))
}

/// Queues `job` on the OS thread once `delay` has passed.
pub(crate) fn submit_after(delay: Duration, job: impl FnOnce() + Send + 'static) {
    // A deadline past the end of time would never come anyway.
    let Some(deadline) = Instant::now().checked_add(delay) else {
        return;
    };
    if let Err(error) = OS_THREAD.send(Message::RunAt(deadline, Box::new(job))) {
        log_error!("couldn't start the notification OS thread: {error}");
    }
}

/// Queues a job that hands its OS call's answer to `on_result` on the callback thread.
///
/// Both threads start first, so a call that fails here never calls `on_result`.
pub(crate) fn submit_with_callback<T: Send + 'static>(
    on_result: impl FnOnce(Result<T>) + Send + 'static,
    job: impl FnOnce(Callback<T>) + Send + 'static,
) -> Result<()> {
    start()?;
    callback::start()?;
    let callback = Callback::new(on_result);
    queue(move || job(callback))
}

/// Waits up to `timeout` for every job queued so far to run, returning whether they did.
pub(crate) fn flush(timeout: Duration) -> bool {
    if OS_THREAD.is_current() {
        return false;
    }
    if !OS_THREAD.is_running() {
        return true;
    }
    let (done, finished) = mpsc::channel();
    let marker: Job = Box::new(move || {
        let _ = done.send(());
    });
    OS_THREAD.send(Message::Run(marker)).is_ok() && finished.recv_timeout(timeout).is_ok()
}

/// Starts the OS thread, so jobs queued from here on can always run.
pub(crate) fn start() -> Result<()> {
    OS_THREAD.start()
}

pub(crate) fn is_running() -> bool {
    OS_THREAD.is_running()
}

fn run_jobs(receiver: Receiver<Message>) {
    run_caught(sys::init_os_thread);
    let mut timed = BinaryHeap::new();
    let mut order: u64 = 0;
    loop {
        while timed
            .peek()
            .is_some_and(|next: &Timed| next.deadline <= Instant::now())
        {
            if let Some(due) = timed.pop() {
                run_caught(due.job);
            }
        }
        let message = match timed.peek() {
            Some(next) => {
                match receiver.recv_timeout(next.deadline.saturating_duration_since(Instant::now()))
                {
                    Ok(message) => message,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            None => match receiver.recv() {
                Ok(message) => message,
                Err(_) => return,
            },
        };
        match message {
            Message::Run(job) => run_caught(job),
            Message::RunAt(deadline, job) => {
                timed.push(Timed {
                    deadline,
                    order,
                    job,
                });
                order = order.wrapping_add(1);
            }
        }
    }
}

/// A job waiting for its deadline. Jobs due at the same time run in the order they were queued.
struct Timed {
    deadline: Instant,
    order: u64,
    job: Job,
}

impl PartialEq for Timed {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Timed {}

impl PartialOrd for Timed {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Timed {
    // Reversed, so the max-heap pops the earliest deadline first.
    fn cmp(&self, other: &Self) -> Ordering {
        (other.deadline, other.order).cmp(&(self.deadline, self.order))
    }
}
