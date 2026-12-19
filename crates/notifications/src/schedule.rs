//! The in-process scheduler, for platforms whose OS can't show a notification later by itself.
//!
//! All of its state lives on the OS thread, so it applies in call order with every other call.

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::atomic::{
        AtomicBool,
        Ordering::{Relaxed, SeqCst},
    },
    time::{Duration, SystemTime},
};

use crate::{
    dispatch, lazy_thread::catch_panic, lifetime, notification::NotificationOptions, show, sys,
    Result,
};

/// The longest the crate's own timer waits, as it doesn't count time spent suspended: the
/// scheduler looks at the wall clock again at least this often.
const MAX_TIMER_DELAY: Duration = Duration::from_secs(60);

/// Set once the backend's alarm couldn't be set, which is logged only the first time.
static ALARM_FAILED: AtomicBool = AtomicBool::new(false);
/// Set while a notification waits here for its time, which needs the process.
static HAS_PENDING: AtomicBool = AtomicBool::new(false);

thread_local! {
    static SCHEDULE: RefCell<Schedule> = RefCell::new(Schedule::default());
}

#[derive(Default)]
struct Schedule {
    /// The notifications waiting to be shown.
    /// The key is a notification's id, and the value is its options with its wall-clock deadline.
    entries: HashMap<String, (NotificationOptions, SystemTime)>,
    /// The deadline the alarm is set for: the backend's, or else the crate's own timer, which
    /// looks again at least every `MAX_TIMER_DELAY` until then.
    alarm_at: Option<SystemTime>,
    /// Goes up whenever `alarm_at` changes, so the crate's own timers for an old one stay quiet.
    alarm_generation: u64,
}

impl Schedule {
    /// Removes the pending showing `options` replaces. `options` stays replace-only only if that
    /// one was too, since one that wasn't would have shown.
    fn remove_replaced(&mut self, options: &mut NotificationOptions) -> bool {
        let Some((pending, _)) = self.entries.remove(&options.id) else {
            return false;
        };
        options.replace_only &= pending.replace_only;
        true
    }

    /// Moves the alarm, which silences the crate's own timers for where it was.
    fn set_alarm_at(&mut self, alarm_at: Option<SystemTime>) {
        if alarm_at != self.alarm_at {
            self.alarm_at = alarm_at;
            self.alarm_generation += 1;
        }
    }
}

/// The backend's alarm went off: due notifications are shown through the OS thread.
pub(crate) fn wake() {
    dispatch::submit(|| {
        let now = SystemTime::now();
        let mut due: Vec<(NotificationOptions, SystemTime)> =
            SCHEDULE.with_borrow_mut(|schedule| {
                schedule.set_alarm_at(None);
                let due_ids: Vec<String> = schedule
                    .entries
                    .iter()
                    .filter(|(_, (_, deadline))| *deadline <= now)
                    .map(|(id, _)| id.clone())
                    .collect();
                due_ids
                    .iter()
                    .filter_map(|id| schedule.entries.remove(id))
                    .collect()
            });
        due.sort_by_key(|(_, deadline)| *deadline);
        for (options, _) in due {
            show_due(options, sys::show, sys::show_may_have_happened);
        }
        update_alarm();
    });
}

/// Shows `options` now that it's due, with the backend's `show` and `show_may_have_happened`,
/// passed in so tests can fake them. A panic in `show` stops only this one, so the rest of what's
/// due still shows and the alarm is set again.
pub(crate) fn show_due(
    mut options: NotificationOptions,
    show: impl FnOnce(&NotificationOptions) -> Result<()>,
    may_have_happened: impl FnOnce() -> bool,
) {
    // Its image was checked when it was scheduled, so one that went since is left out. Its
    // messages' pictures are checked only now, and the ones that can't be used are left out.
    if let Err(error) = check_image(&options) {
        log_warn!(
            "couldn't use the image of notification {}, so leaving it out: {error}",
            options.id
        );
        options.image = None;
    }
    options.leave_out_unusable_message_images();
    match catch_panic(|| show(&options)) {
        Some(Ok(())) => {}
        Some(Err(error)) => {
            log_error!(
                "couldn't show scheduled notification {}: {error}",
                options.id
            );
            // It never showed, so like a closed one it has no bar left to move.
            if options.progress.is_some() && !may_have_happened() {
                show::remove_closed_progress(&options.id, options.progress_generation);
            }
        }
        // It may have shown, so it keeps its bar.
        None => log_error!("showing scheduled notification {} panicked", options.id),
    }
}

/// Fails as the backend's `show` would on an image it can't use, on Android and Linux, which
/// schedule in the process: with `Error::Io` if it can't be read, and with
/// `Error::InvalidNotification` if its path isn't UTF-8, since both pass it on as text.
pub(crate) fn check_image(options: &NotificationOptions) -> Result<()> {
    options
        .image
        .as_deref()
        .map_or(Ok(()), crate::check_image_file)
}

/// On the OS thread: whether `id` has a pending showing.
pub(crate) fn is_pending(id: &str) -> bool {
    SCHEDULE.with_borrow(|schedule| schedule.entries.contains_key(id))
}

/// On any thread: whether a notification waits here for its time, which needs the process.
pub(crate) fn has_any_pending() -> bool {
    HAS_PENDING.load(SeqCst)
}

/// On the OS thread: shows `options` at its `scheduled_time`, replacing an earlier one with its id.
pub(crate) fn add(mut options: NotificationOptions) {
    let Some(deadline) = options.scheduled_time.take() else {
        return;
    };
    SCHEDULE.with_borrow_mut(|schedule| {
        schedule.remove_replaced(&mut options);
        schedule
            .entries
            .insert(options.id.clone(), (options, deadline));
    });
    update_alarm();
}

/// `add` without setting the alarm, so tests across the crate can make a showing pending.
#[cfg(test)]
pub(crate) fn add_without_alarm(options: NotificationOptions, deadline: SystemTime) {
    SCHEDULE.with_borrow_mut(|schedule| {
        schedule
            .entries
            .insert(options.id.clone(), (options, deadline));
    });
}

/// Removes `id`'s pending showing and returns its options, so tests across the crate can see
/// what's kept for later.
#[cfg(test)]
pub(crate) fn take_pending(id: &str) -> Option<NotificationOptions> {
    let pending = SCHEDULE.with_borrow(|schedule| schedule.entries.get(id).cloned());
    remove(id);
    pending.map(|(options, _)| options)
}

/// On the OS thread: hands `options` to `show` in place of its in-process pending showing, which
/// stays only if the show failed before the OS could take it.
pub(crate) fn show_now(
    options: NotificationOptions,
    show: impl FnOnce(&NotificationOptions) -> Result<()>,
) -> Result<()> {
    show_now_with(options, show, sys::show_may_have_happened)
}

/// `show_now` with the backend's `show_may_have_happened` passed in, so tests can fake it.
fn show_now_with(
    mut options: NotificationOptions,
    show: impl FnOnce(&NotificationOptions) -> Result<()>,
    may_have_happened: impl FnOnce() -> bool,
) -> Result<()> {
    let pending_replace_only = SCHEDULE.with_borrow(|schedule| {
        schedule
            .entries
            .get(&options.id)
            .map(|(pending, _)| pending.replace_only)
    });
    // Stays replace-only only if the pending one was too, since one that wasn't would have shown.
    if let Some(pending_replace_only) = pending_replace_only {
        options.replace_only &= pending_replace_only;
    }
    let result = show(&options);
    // A show the OS took before failing may be on screen, and the pending one would be a second.
    if pending_replace_only.is_some() && (result.is_ok() || may_have_happened()) {
        remove(&options.id);
    }
    result
}

/// On the OS thread: removes `id`'s pending showing.
pub(crate) fn remove(id: &str) {
    if SCHEDULE
        .with_borrow_mut(|schedule| schedule.entries.remove(id))
        .is_some()
    {
        update_alarm();
    }
}

/// On the OS thread: removes every pending showing.
pub(crate) fn clear() {
    let removed_any = SCHEDULE.with_borrow_mut(|schedule| {
        let removed_any = !schedule.entries.is_empty();
        schedule.entries.clear();
        removed_any
    });
    if removed_any {
        update_alarm();
    }
}

/// On the OS thread at exit: drops every pending showing and the alarm with them.
pub(crate) fn stop() {
    let had_alarm = SCHEDULE.with_borrow_mut(|schedule| {
        schedule.entries.clear();
        let had_alarm = schedule.alarm_at.is_some();
        schedule.set_alarm_at(None);
        had_alarm
    });
    if had_alarm {
        sys::cancel_wake();
    }
    update_has_pending();
}

/// Points the alarm at the earliest deadline, or turns it off when nothing is waiting.
fn update_alarm() {
    update_alarm_with(sys::wake_at, sys::cancel_wake, |delay, generation| {
        // A timer can't be taken back, so one for an alarm that has moved since does nothing.
        dispatch::submit_after(delay, move || wake_if_current(generation, wake));
    });
    update_has_pending();
}

/// Says whether anything still waits, which `wake` only does once what was due has shown. The
/// first one waiting needs the process, and the last one going may leave it with nothing to do.
fn update_has_pending() {
    let has_pending = SCHEDULE.with_borrow(|schedule| !schedule.entries.is_empty());
    let had_pending = HAS_PENDING.swap(has_pending, SeqCst);
    if has_pending && !had_pending {
        lifetime::note_needed();
    } else if had_pending && !has_pending {
        lifetime::queue_idle_check();
    }
}

/// `update_alarm` with the backend's alarm calls and the crate's own timer passed in, so tests
/// can fake them. The timer gets its delay and the alarm's generation.
fn update_alarm_with(
    wake_at: impl FnOnce(SystemTime) -> Result<()>,
    cancel_wake: impl FnOnce(),
    start_timer: impl FnOnce(Duration, u64),
) {
    let next = SCHEDULE.with_borrow_mut(|schedule| {
        let earliest = schedule
            .entries
            .values()
            .map(|(_, deadline)| *deadline)
            .min();
        if earliest == schedule.alarm_at {
            return None;
        }
        schedule.set_alarm_at(earliest);
        Some((earliest, schedule.alarm_generation))
    });
    match next {
        None => {}
        Some((None, _)) => cancel_wake(),
        Some((Some(deadline), generation)) => {
            if let Err(error) = wake_at(deadline) {
                // Once, as the timer comes back here at least every minute.
                if !ALARM_FAILED.swap(true, Relaxed) {
                    log_warn!(
                        "couldn't set the notification alarm, so the app keeps time itself: {error}"
                    );
                }
                let delay = deadline
                    .duration_since(SystemTime::now())
                    .unwrap_or(Duration::ZERO);
                // A timer that goes off early finds nothing due, and sets the alarm again.
                start_timer(delay.min(MAX_TIMER_DELAY), generation);
            }
        }
    }
}

/// On the OS thread: calls `wake` if the alarm is still where it was when it got `generation`.
/// `wake` is passed in so tests can fake it.
fn wake_if_current(generation: u64, wake: impl FnOnce()) {
    if SCHEDULE.with_borrow(|schedule| schedule.alarm_generation == generation) {
        wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Conversation, Error, Message, Notification, Person};

    #[test]
    fn is_pending_while_scheduled() {
        let options = Notification::new()
            .set_id("is-pending-test")
            .set_title("t")
            .options;
        assert!(!is_pending("is-pending-test"));
        add_without_alarm(options, SystemTime::now() + Duration::from_secs(600));
        assert!(is_pending("is-pending-test"));
        assert!(!is_pending("other-test"));
        SCHEDULE.with_borrow_mut(|schedule| schedule.entries.remove("is-pending-test"));
        assert!(!is_pending("is-pending-test"));
    }

    #[test]
    fn timer_for_an_alarm_that_moved_stays_quiet() {
        let options = Notification::new()
            .set_id("timer-test")
            .set_title("t")
            .options;
        let now = SystemTime::now();
        let mut timers = Vec::new();
        // The backend's alarm can't be set, so each change starts a timer of the crate's own.
        let mut wait_until = |deadline| {
            add_without_alarm(options.clone(), deadline);
            update_alarm_with(
                |_| Err(Error::Platform("failed".to_owned())),
                || unreachable!(),
                |delay, generation| timers.push((delay, generation)),
            );
        };
        wait_until(now + Duration::from_secs(600));
        wait_until(now + Duration::from_secs(30));
        assert_eq!(timers.len(), 2);
        let ((first_delay, first), (second_delay, second)) = (timers[0], timers[1]);
        // Capped, so the wall clock gets a look within a minute, even after a suspend.
        assert_eq!(first_delay, MAX_TIMER_DELAY);
        assert!(second_delay <= Duration::from_secs(30));
        // Only the timer for where the alarm is now wakes the scheduler.
        let mut woken = Vec::new();
        for generation in [first, second] {
            wake_if_current(generation, || woken.push(generation));
        }
        assert_eq!(woken, [second]);
    }

    #[test]
    fn due_show_leaves_out_an_image_that_went() {
        let mut options = Notification::new()
            .set_id("due-image-test")
            .set_title("t")
            .options;
        let image = format!("robius-notifications-gone-{}.png", std::process::id());
        options.image = Some(std::env::temp_dir().join(image));
        let mut shown_image = None;
        show_due(
            options,
            |options| {
                shown_image = Some(options.image.clone());
                Ok(())
            },
            || unreachable!(),
        );
        // It still shows, only without the image.
        assert_eq!(shown_image, Some(None));
    }

    #[test]
    fn due_show_leaves_out_a_message_image_that_went() {
        let image = format!(
            "robius-notifications-gone-message-{}.png",
            std::process::id()
        );
        let message = Message::new(Person::new("p", "Pat"), "Hi", SystemTime::UNIX_EPOCH)
            .set_image(std::env::temp_dir().join(image));
        let options = Notification::new()
            .set_id("due-message-image-test")
            .set_conversation(Conversation::new("c", "Chat"))
            .add_message(message)
            .options;
        let mut shown_image = None;
        show_due(
            options,
            |options| {
                shown_image = Some(options.messages[0].image.clone());
                Ok(())
            },
            || unreachable!(),
        );
        assert_eq!(shown_image, Some(None));
    }

    #[test]
    fn due_show_that_panics_stops_only_itself() {
        let options = Notification::new()
            .set_id("due-panic-test")
            .set_title("t")
            .options;
        // It returns, so the rest of what's due still shows and the alarm is set again.
        show_due(options, |_| panic!("a backend panicked"), || unreachable!());
    }

    #[test]
    fn remove_drops_a_scheduled_notification() {
        let options = Notification::new()
            .set_id("scheduled-test")
            .set_title("t")
            .set_scheduled_time(SystemTime::now() + Duration::from_secs(600))
            .options;
        add(options);
        let is_scheduled =
            || SCHEDULE.with_borrow(|schedule| schedule.entries.contains_key("scheduled-test"));
        assert!(is_scheduled());

        remove("scheduled-test");
        assert!(!is_scheduled());
    }

    #[test]
    fn failed_show_keeps_the_pending_showing() {
        let notification = Notification::new().set_id("keep-test").set_title("t");
        let pending = notification
            .clone()
            .set_scheduled_time(SystemTime::now() + Duration::from_secs(600));
        add(pending.options);
        let is_scheduled =
            || SCHEDULE.with_borrow(|schedule| schedule.entries.contains_key("keep-test"));

        let options = notification.options;
        assert!(show_now(options.clone(), |_| Err(Error::PermissionDenied)).is_err());
        assert!(is_scheduled());

        assert!(show_now(options, |_| Ok(())).is_ok());
        assert!(!is_scheduled());
    }

    #[test]
    fn show_that_may_have_happened_drops_the_pending_showing() {
        let notification = Notification::new().set_id("may-have-test").set_title("t");
        let pending = notification
            .clone()
            .set_scheduled_time(SystemTime::now() + Duration::from_secs(600));
        add(pending.options);
        let is_scheduled =
            || SCHEDULE.with_borrow(|schedule| schedule.entries.contains_key("may-have-test"));
        let failed = || Err(Error::Platform("failed".to_owned()));

        let options = notification.options;
        assert!(show_now_with(options.clone(), |_| failed(), || false).is_err());
        assert!(is_scheduled());

        // The app still hears of the failure.
        let result = show_now_with(options, |_| failed(), || true);
        assert!(matches!(result, Err(Error::Platform(_))));
        assert!(!is_scheduled());
    }

    #[test]
    fn show_now_is_replace_only_only_if_the_pending_one_was() {
        let notification = |replace_only| {
            Notification::new()
                .set_id("replace-only-test")
                .set_title("t")
                .set_replace_only(replace_only)
        };
        let add_pending = |replace_only| {
            let pending = notification(replace_only)
                .set_scheduled_time(SystemTime::now() + Duration::from_secs(600));
            add(pending.options);
        };
        let shown_replace_only = || {
            let mut shown = None;
            show_now(notification(true).options, |options| {
                shown = Some(options.replace_only);
                Ok(())
            })
            .unwrap();
            shown
        };

        add_pending(false);
        assert_eq!(shown_replace_only(), Some(false));
        add_pending(true);
        assert_eq!(shown_replace_only(), Some(true));
        let is_pending =
            || SCHEDULE.with_borrow(|schedule| schedule.entries.contains_key("replace-only-test"));
        // Nothing is pending now.
        assert!(!is_pending());
        assert_eq!(shown_replace_only(), Some(true));
    }
}
