//! The in-process scheduler, for platforms whose OS can't show a notification later by itself.
//!
//! All of its state lives on the OS thread, so it applies in call order with every other call.

use std::{
    cell::RefCell,
    collections::HashMap,
    time::{Duration, SystemTime},
};

use crate::{dispatch, notification::NotificationOptions, sys, Result};

thread_local! {
    static SCHEDULE: RefCell<Schedule> = RefCell::new(Schedule::default());
}

#[derive(Default)]
struct Schedule {
    /// The notifications waiting to be shown.
    /// The key is a notification's id, and the value is its options with its wall-clock deadline.
    entries: HashMap<String, (NotificationOptions, SystemTime)>,
    /// The deadline the backend's alarm (or the crate's own timer) goes off at.
    alarm_at: Option<SystemTime>,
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
}

/// The backend's alarm went off: due notifications are shown through the OS thread.
pub(crate) fn wake() {
    dispatch::submit(|| {
        let now = SystemTime::now();
        let mut due: Vec<(NotificationOptions, SystemTime)> =
            SCHEDULE.with_borrow_mut(|schedule| {
                schedule.alarm_at = None;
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
            if let Err(error) = sys::show(&options) {
                log_error!(
                    "couldn't show scheduled notification {}: {error}",
                    options.id
                );
            }
        }
        update_alarm();
    });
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
        schedule.alarm_at.take().is_some()
    });
    if had_alarm {
        sys::cancel_wake();
    }
}

/// Points the alarm at the earliest deadline, or turns it off when nothing is waiting.
fn update_alarm() {
    let next = SCHEDULE.with_borrow_mut(|schedule| {
        let earliest = schedule
            .entries
            .values()
            .map(|(_, deadline)| *deadline)
            .min();
        if earliest == schedule.alarm_at {
            return None;
        }
        schedule.alarm_at = earliest;
        Some(earliest)
    });
    match next {
        None => {}
        Some(None) => sys::cancel_wake(),
        Some(Some(deadline)) => {
            if let Err(error) = sys::wake_at(deadline) {
                log_warn!(
                    "couldn't set the notification alarm, so the app keeps time itself: {error}"
                );
                let delay = deadline
                    .duration_since(SystemTime::now())
                    .unwrap_or(Duration::ZERO);
                dispatch::submit_after(delay, wake);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Error, Notification};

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
