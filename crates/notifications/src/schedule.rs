//! The in-process scheduler, for platforms whose OS can't show a notification later by itself.
//!
//! All of its state lives on the OS thread, so it applies in call order with every other call.

use std::{
    cell::RefCell,
    collections::HashMap,
    time::{Duration, SystemTime},
};

use crate::{dispatch, notification::NotificationOptions, sys};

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

/// On the OS thread: removes the pending showing `options` replaces, since it shows now instead.
pub(crate) fn remove_replaced(options: &mut NotificationOptions) {
    if SCHEDULE.with_borrow_mut(|schedule| schedule.remove_replaced(options)) {
        update_alarm();
    }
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
    use crate::Notification;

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
}
