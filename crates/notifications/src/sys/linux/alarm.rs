//! The in-process scheduler's alarm: a `timerfd` on the wall clock, so a suspend or a clock change
//! can't make a scheduled notification late.

use std::{
    cell::RefCell,
    io, mem,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        Arc,
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{schedule, Error, Result};

thread_local! {
    /// Started the first time something is scheduled.
    static ALARM: RefCell<Option<Arc<Alarm>>> = const { RefCell::new(None) };
}

struct Alarm {
    timer: OwnedFd,
    /// Set if reading the timer failed, so the scheduler keeps time itself from then on.
    failed: AtomicBool,
}

/// Calls `schedule::wake` at `deadline`, and also whenever the wall clock is set.
pub(crate) fn wake_at(deadline: SystemTime) -> Result<()> {
    let since_epoch = deadline.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = libc::time_t::try_from(since_epoch.as_secs())
        .map_err(|_| Error::Platform("the notification alarm can't reach that far".to_owned()))?;
    // SAFETY: `itimerspec` is plain integers, so all zeros is a valid value.
    let mut time: libc::itimerspec = unsafe { mem::zeroed() };
    time.it_value.tv_sec = seconds;
    time.it_value.tv_nsec = since_epoch.subsec_nanos() as _;
    // All zeros would stop the timer instead of firing it at once.
    if since_epoch.is_zero() {
        time.it_value.tv_nsec = 1;
    }
    let alarm = ALARM.with_borrow_mut(|alarm| -> Result<Arc<Alarm>> {
        if let Some(alarm) = alarm {
            return Ok(alarm.clone());
        }
        // SAFETY: takes no pointers, and the result is checked.
        let timer = unsafe { libc::timerfd_create(libc::CLOCK_REALTIME, libc::TFD_CLOEXEC) };
        if timer < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let started = Arc::new(Alarm {
            // SAFETY: `timer` is a new descriptor that nothing else owns.
            timer: unsafe { OwnedFd::from_raw_fd(timer) },
            failed: AtomicBool::new(false),
        });
        let waiting = started.clone();
        thread::Builder::new()
            .name("robius-notifications-alarm".to_owned())
            .spawn(move || wait(&waiting))?;
        Ok(alarm.insert(started).clone())
    })?;
    if alarm.failed.load(SeqCst) {
        return Err(Error::Platform("the notification alarm stopped".to_owned()));
    }
    set_timer(
        &alarm,
        libc::TFD_TIMER_ABSTIME | libc::TFD_TIMER_CANCEL_ON_SET,
        &time,
    )
    .map_err(Error::Io)
}

pub(crate) fn cancel_wake() {
    ALARM.with_borrow(|alarm| {
        if let Some(alarm) = alarm {
            // SAFETY: as in `wake_at`; all zeros stops the timer.
            let stopped: libc::itimerspec = unsafe { mem::zeroed() };
            if let Err(error) = set_timer(alarm, 0, &stopped) {
                log_warn!("couldn't stop the notification alarm: {error}");
            }
        }
    });
}

/// Wakes the scheduler each time the timer fires or the wall clock is set.
/// Setting the timer from the OS thread moves the deadline this is blocked on.
fn wait(alarm: &Alarm) {
    let mut expirations = 0u64;
    loop {
        // SAFETY: reads at most 8 bytes into `expirations`.
        let read = unsafe {
            libc::read(
                alarm.timer.as_raw_fd(),
                (&mut expirations as *mut u64).cast(),
                mem::size_of::<u64>(),
            )
        };
        if read >= 0 {
            schedule::wake();
            continue;
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => {}
            // The wall clock was set, so a deadline may have passed.
            Some(libc::ECANCELED) => schedule::wake(),
            _ => {
                log_error!("the notification alarm stopped: {error}");
                alarm.failed.store(true, SeqCst);
                // The scheduler then sets its own timer for what's still waiting.
                schedule::wake();
                return;
            }
        }
    }
}

fn set_timer(alarm: &Alarm, flags: libc::c_int, time: &libc::itimerspec) -> io::Result<()> {
    // SAFETY: the timer is open, and `time` outlives the call.
    let result =
        unsafe { libc::timerfd_settime(alarm.timer.as_raw_fd(), flags, time, ptr::null_mut()) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
