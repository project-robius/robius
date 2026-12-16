//! Showing, updating and removing notifications.

use std::{
    collections::{hash_map::RandomState, HashMap},
    hash::BuildHasher,
    sync::{
        atomic::{AtomicUsize, Ordering::Relaxed},
        Mutex, OnceLock,
    },
    time::{Duration, SystemTime},
};

use crate::{
    callback::{self, Callback},
    dispatch, lock,
    notification::{
        is_valid_id, is_valid_notification_id, sanitize_text, MessageLayout, NotificationOptions,
        MAX_CONVERSATION_MESSAGES,
    },
    schedule,
    sys::{self, Scheduling},
    Error, Notification, Progress, Result,
};

/// A scheduled time closer than this is shown right away.
const SCHEDULE_NOW_THRESHOLD: Duration = Duration::from_millis(50);

impl Notification {
    /// Hands it to the OS without waiting and returns its id; OS-side failures are only logged.
    pub fn show(self) -> Result<String> {
        show(self.options, None)
    }

    /// Like `show`, and `on_shown` gets the OS's answer later, on the crate's callback thread.
    pub fn show_then<F>(self, on_shown: F) -> Result<String>
    where
        F: FnOnce(Result<()>) + Send + 'static,
    {
        show(self.options, Some(Box::new(on_shown)))
    }
}

/// Moves a showing notification's progress bar without alerting again; dropped if it isn't showing.
///
/// Returns `Error::InvalidNotification` for an id without a progress bar, or one cancelled or
/// closed since, where the crate hears of the close.
pub fn update_progress(id: &str, progress: Progress) -> Result<()> {
    sys::ensure_available()?;
    if !is_valid_notification_id(id) || !progress.is_valid() {
        return Err(Error::InvalidNotification);
    }
    let mut cache = lock(get_progress_cache());
    let options = cache
        .entries
        .get_mut(id)
        .ok_or(Error::InvalidNotification)?;
    options.progress = Some(progress);
    let options = options.clone();
    cache.changes += 1;
    dispatch::queue(move || {
        if let Err(error) = sys::update_progress(&options) {
            log_error!(
                "couldn't update the progress of notification {}: {error}",
                options.id
            );
        }
    })
}

/// Sets the app's badge; 0 clears it. Shown each platform's way, and ignored where launchers
/// count notifications.
pub fn set_app_badge(count: u32) -> Result<()> {
    sys::ensure_available()?;
    dispatch::queue(move || {
        if let Err(error) = sys::set_app_badge(count) {
            log_error!("couldn't set the app badge: {error}");
        }
    })
}

/// Removes a notification by id, whether it's showing or still scheduled.
pub fn cancel(id: &str) -> Result<()> {
    sys::ensure_available()?;
    if !is_valid_notification_id(id) {
        return Err(Error::InvalidNotification);
    }
    let mut cache = lock(get_progress_cache());
    cache.entries.remove(id);
    cache.changes += 1;
    let id = id.to_owned();
    dispatch::queue(move || {
        schedule::remove(&id);
        #[cfg(any(target_vendor = "apple", target_os = "windows"))]
        crate::split::remove_tracked(&id);
        if let Err(error) = sys::cancel(&id) {
            log_error!("couldn't cancel notification {id}: {error}");
        }
    })
}

/// Removes all of this app's notifications, showing or scheduled.
pub fn cancel_all() -> Result<()> {
    sys::ensure_available()?;
    let mut cache = lock(get_progress_cache());
    cache.entries.clear();
    cache.changes += 1;
    dispatch::queue(|| {
        schedule::clear();
        #[cfg(any(target_vendor = "apple", target_os = "windows"))]
        crate::split::clear_tracked();
        if let Err(error) = sys::cancel_all() {
            log_error!("couldn't cancel every notification: {error}");
        }
    })
}

/// Removes what the OS keeps about a conversation (Android shortcut and channels, Apple donations).
/// Call it when the user leaves the conversation, not when they read it.
pub fn remove_conversation(conversation_id: &str) -> Result<()> {
    sys::ensure_available()?;
    if !is_valid_id(conversation_id) {
        return Err(Error::InvalidNotification);
    }
    let conversation_id = conversation_id.to_owned();
    dispatch::queue(move || {
        if let Err(error) = sys::remove_conversation(&conversation_id) {
            log_error!("couldn't remove conversation {conversation_id}: {error}");
        }
    })
}

/// Like `remove_conversation`, for every conversation. Call it at logout.
pub fn remove_all_conversations() -> Result<()> {
    sys::ensure_available()?;
    dispatch::queue(|| {
        if let Err(error) = sys::remove_all_conversations() {
            log_error!("couldn't remove every conversation: {error}");
        }
    })
}

/// What to show after the user replied from a notification.
#[derive(Clone, Debug, Default)]
pub struct ReplyUpdate {
    /// The reply, added once as the user's own message where the notification shows it (Android).
    pub reply: Option<String>,
    /// A short status on the notification itself, like "Sending…"; `None` clears it.
    pub status: Option<String>,
    /// Shown as its own notification where notifications have no status line.
    pub notice: Option<Notification>,
    /// The reply went out: the notification stays with the reply on it, or goes, per platform.
    pub is_sent: bool,
}

/// A `ReplyUpdate` on its way to a backend, its notice already validated and sanitized.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReplyUpdateOptions {
    pub(crate) reply: Option<String>,
    pub(crate) status: Option<String>,
    pub(crate) notice: Option<NotificationOptions>,
    pub(crate) is_sent: bool,
}

/// Shows how a quick reply typed on notification `id` is going, the platform's way.
pub fn update_after_reply(id: &str, update: ReplyUpdate) -> Result<()> {
    sys::ensure_available()?;
    if !is_valid_notification_id(id) {
        return Err(Error::InvalidNotification);
    }
    let ReplyUpdate {
        reply,
        status,
        notice,
        is_sent,
    } = update;
    let update = ReplyUpdateOptions {
        reply: reply.map(sanitize),
        status: status.map(sanitize),
        notice: notice
            .map(|notice| prepare_notice(notice.options))
            .transpose()?,
        is_sent,
    };
    let id = id.to_owned();
    dispatch::queue(move || {
        if let Err(error) = sys::update_after_reply(&id, update) {
            log_error!("couldn't update notification {id} after a reply: {error}");
        }
    })
}

/// Validates and cleans up a notice the crate shows on the app's behalf, which shows right away
/// and never splits.
pub(crate) fn prepare_notice(mut options: NotificationOptions) -> Result<NotificationOptions> {
    options.scheduled_time = None;
    options.message_layout = MessageLayout::Combined;
    prepare(options)
}

/// A backend saw progress notification `id` close: drops its progress, unless it was shown again.
#[cfg_attr(target_vendor = "apple", allow(dead_code))]
pub(crate) fn remove_closed_progress(id: &str, progress_generation: u64) {
    let mut cache = lock(get_progress_cache());
    // Counted even when nothing goes, as what closed may be what a failed show would put back.
    cache.changes += 1;
    if cache
        .entries
        .get(id)
        .is_some_and(|options| options.progress_generation == progress_generation)
    {
        cache.entries.remove(id);
    }
}

/// An id for a notification shown without one: unique in this run, and unlike any earlier run's.
pub(crate) fn generate_id() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!(
        "robius-notification-{:016x}-{}",
        get_run_seed(),
        NEXT.fetch_add(1, Relaxed)
    )
}

/// Random for each run, so ids and generations built on it can't match an earlier run's.
fn get_run_seed() -> u64 {
    static RUN_SEED: OnceLock<u64> = OnceLock::new();
    *RUN_SEED.get_or_init(|| RandomState::new().hash_one(()))
}

fn show(
    options: NotificationOptions,
    on_shown: Option<Box<dyn FnOnce(Result<()>) + Send>>,
) -> Result<String> {
    sys::ensure_available()?;
    let mut options = prepare(options)?;
    if options.scheduled_time.is_some() && matches!(sys::SCHEDULING, Scheduling::Unsupported) {
        return Err(Error::Unsupported);
    }

    dispatch::start()?;
    let on_shown = match on_shown {
        Some(on_shown) => {
            callback::start()?;
            Some(Callback::new(on_shown))
        }
        None => None,
    };

    let id = options.id.clone();
    let shown_id = id.clone();
    let scheduled_in_process =
        options.scheduled_time.is_some() && matches!(sys::SCHEDULING, Scheduling::InProcess);
    // Updated now rather than on the OS thread, so an update made right after this applies to it.
    let mut cache = lock(get_progress_cache());
    let (replaced, changes) = cache.record_show(&mut options);
    dispatch::submit(move || {
        // A failed show didn't happen, so the id's earlier entry comes back if nothing in the
        // cache changed since.
        let undo_show = || lock(get_progress_cache()).undo_show(&shown_id, replaced, changes);
        let result = show_or_schedule(
            options,
            scheduled_in_process,
            sys::check_available,
            sys::show,
            sys::show_may_have_happened,
            undo_show,
        );
        match on_shown {
            Some(on_shown) => on_shown.send(result),
            None => {
                if let Err(error) = result {
                    log_error!("couldn't show notification {shown_id}: {error}");
                }
            }
        }
    });
    Ok(id)
}

/// On the OS thread: shows or schedules `options`, calling `undo_show` if that failed before the
/// OS could take it. The backend calls it makes itself are passed in, so tests can fake them.
fn show_or_schedule(
    options: NotificationOptions,
    scheduled_in_process: bool,
    check_available: impl FnOnce() -> Result<()>,
    show: impl FnOnce(&NotificationOptions) -> Result<()>,
    may_have_happened: impl FnOnce() -> bool,
    undo_show: impl FnOnce(),
) -> Result<()> {
    if scheduled_in_process {
        // No show was tried, so `may_have_happened` would answer for an earlier call.
        check_available()
            .map(|()| schedule::add(options))
            .inspect_err(|_| undo_show())
    } else {
        // A show the OS may have taken before failing keeps its entry.
        schedule::show_now(options, show).inspect_err(|_| {
            if !may_have_happened() {
                undo_show();
            }
        })
    }
}

/// Cleans up and validates options on their way to a backend, giving them an id if they have none.
/// Then it drops a schedule that's due, and only after that decides whether their messages split.
fn prepare(mut options: NotificationOptions) -> Result<NotificationOptions> {
    // Cleaned up first, so text that's only NULs counts as blank.
    options.sanitize();
    options.validate()?;
    let excess = options
        .messages
        .len()
        .saturating_sub(MAX_CONVERSATION_MESSAGES);
    // Only the newest are kept, without the room the rest took.
    if excess > 0 {
        options.messages.drain(..excess);
        options.messages.shrink_to_fit();
    }
    if options.id.is_empty() {
        options.id = generate_id();
        options.has_generated_id = true;
    }
    let due_now = options.scheduled_time.map_or(true, |time| {
        time.duration_since(SystemTime::now())
            .unwrap_or(Duration::ZERO)
            < SCHEDULE_NOW_THRESHOLD
    });
    if due_now {
        options.scheduled_time = None;
    }
    if options.splits_messages() {
        options.progress = None;
    } else {
        // Combined for good, so a backend that later shows it without its schedule can't split it.
        options.message_layout = MessageLayout::Combined;
        if let Some(message) = options.newest_message() {
            options.metadata = options.get_message_metadata(message);
        }
    }
    Ok(options)
}

fn sanitize(mut text: String) -> String {
    sanitize_text(&mut text);
    text
}

/// The options of every notification shown or scheduled with progress, so `update_progress`
/// can re-render one with only its bar moved. Shows, updates and cancels queue their job
/// before unlocking it, so it changes in the same order the OS thread runs them.
fn get_progress_cache() -> &'static Mutex<ProgressCache> {
    static CACHE: OnceLock<Mutex<ProgressCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(ProgressCache {
            entries: HashMap::new(),
            // Android intents can still name a dead run's generations, so each run starts at a
            // random point, halved so counting up never overflows.
            last_generation: get_run_seed() >> 1,
            changes: 0,
        })
    })
}

struct ProgressCache {
    /// The key is a notification's id, and the value is its options, with its latest progress.
    entries: HashMap<String, NotificationOptions>,
    /// The `progress_generation` the latest show with progress got.
    last_generation: u64,
    /// Counts every change and every `undo_show`, so a show that fails can tell whether
    /// anything came after it.
    changes: u64,
}

impl ProgressCache {
    /// Records a show of `options`, giving one with progress the next generation. Returns the
    /// entry it replaced and the count after it, for `undo_show`.
    fn record_show(
        &mut self,
        options: &mut NotificationOptions,
    ) -> (Option<NotificationOptions>, u64) {
        let replaced = if options.progress.is_some() {
            self.last_generation += 1;
            options.progress_generation = self.last_generation;
            self.entries.insert(options.id.clone(), options.clone())
        } else {
            self.entries.remove(&options.id)
        };
        self.changes += 1;
        (replaced, self.changes)
    }

    /// After a show of `id` failed, puts back the entry it replaced, unless anything came after
    /// it. The failure counts too, so a later show can't put back this one's entry.
    fn undo_show(&mut self, id: &str, replaced: Option<NotificationOptions>, changes: u64) {
        if self.changes == changes {
            match replaced {
                Some(replaced) => self.entries.insert(id.to_owned(), replaced),
                None => self.entries.remove(id),
            };
        }
        self.changes += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Conversation, Message, Person};

    #[test]
    fn prepare_keeps_only_the_newest_messages() {
        let sender = Person::new("p", "Pat");
        let conversation = Conversation::new("c", "Chat");
        let mut notification = Notification::new().set_conversation(conversation);
        for i in 0..1000 {
            let message = Message::new(sender.clone(), "Hi", SystemTime::UNIX_EPOCH);
            notification = notification.add_message(message.set_id(format!("m{i}")));
        }
        let messages = prepare(notification.options).unwrap().messages;
        assert_eq!(messages.len(), MAX_CONVERSATION_MESSAGES);
        assert_eq!(messages[0].id.as_deref(), Some("m975"));
        assert_eq!(messages.last().unwrap().id.as_deref(), Some("m999"));
        assert!(messages.capacity() < 2 * MAX_CONVERSATION_MESSAGES);
    }

    #[test]
    fn prepare_marks_only_a_generated_id() {
        let options = prepare(Notification::new().set_title("t").options).unwrap();
        assert!(!options.id.is_empty());
        assert!(options.has_generated_id);

        let options = prepare(Notification::new().set_id("a").set_title("t").options).unwrap();
        assert_eq!(options.id, "a");
        assert!(!options.has_generated_id);
    }

    const PROGRESS: Option<Progress> = Some(Progress::Indeterminate);

    /// A cache of the test's own, with progress entries for `a` and `other`.
    fn create_cache() -> ProgressCache {
        let mut cache = ProgressCache {
            entries: HashMap::new(),
            last_generation: 0,
            changes: 0,
        };
        for id in ["a", "other"] {
            cache.record_show(&mut build_options(id, "Shown", PROGRESS));
        }
        cache
    }

    fn build_options(id: &str, title: &str, progress: Option<Progress>) -> NotificationOptions {
        let mut options = Notification::new().set_id(id).set_title(title).options;
        options.progress = progress;
        options
    }

    #[test]
    fn failed_progress_show_puts_back_the_entry_it_replaced() {
        let mut cache = create_cache();
        let before = cache.entries.clone();
        // An id that had no entry is left with none.
        for id in ["a", "new"] {
            let mut failed = build_options(id, "Failed", PROGRESS);
            let (replaced, changes) = cache.record_show(&mut failed);
            assert_ne!(cache.entries, before);
            cache.undo_show(id, replaced, changes);
            assert_eq!(cache.entries, before);
        }
    }

    #[test]
    fn failed_show_without_progress_puts_back_the_entry_it_removed() {
        let mut cache = create_cache();
        let before = cache.entries.clone();
        let (replaced, changes) = cache.record_show(&mut build_options("a", "Failed", None));
        assert!(!cache.entries.contains_key("a"));
        cache.undo_show("a", replaced, changes);
        assert_eq!(cache.entries, before);
    }

    #[test]
    fn failed_show_puts_back_nothing_after_a_later_change() {
        let later_changes: [fn(&mut ProgressCache); 3] = [
            |cache| {
                cache.record_show(&mut build_options("a", "Later", PROGRESS));
            },
            |cache| {
                cache.record_show(&mut build_options("a", "Later", None));
            },
            // An update, cancel or close, even one that leaves the entry as the show did.
            |cache| cache.changes += 1,
        ];
        for progress in [PROGRESS, None] {
            for later_change in later_changes {
                let mut cache = create_cache();
                let (replaced, changes) =
                    cache.record_show(&mut build_options("a", "Failed", progress));
                later_change(&mut cache);
                let after = cache.entries.clone();
                cache.undo_show("a", replaced, changes);
                assert_eq!(cache.entries, after);
            }
        }

        // A later show that fails too doesn't put back the entry of the failed one before it.
        let mut cache = create_cache();
        let (first_replaced, first_changes) =
            cache.record_show(&mut build_options("a", "First", PROGRESS));
        let (second_replaced, second_changes) =
            cache.record_show(&mut build_options("a", "Second", None));
        let after = cache.entries.clone();
        cache.undo_show("a", first_replaced, first_changes);
        cache.undo_show("a", second_replaced, second_changes);
        assert_eq!(cache.entries, after);
    }

    #[test]
    fn failed_show_is_undone_unless_the_os_may_have_taken_it() {
        for may_have_happened in [false, true] {
            let mut is_undone = false;
            let result = show_or_schedule(
                build_options("a", "Failed", PROGRESS),
                false,
                || unreachable!(),
                |_| Err(Error::Platform("failed".to_owned())),
                || may_have_happened,
                || is_undone = true,
            );
            assert!(matches!(result, Err(Error::Platform(_))));
            // One the OS may have taken may be on screen, so it keeps its entry.
            assert_eq!(is_undone, !may_have_happened);
        }
    }

    #[test]
    fn failed_scheduling_puts_back_the_entry_it_replaced() {
        let mut cache = create_cache();
        let before = cache.entries.clone();
        let mut options = build_options("a", "Scheduled", PROGRESS);
        options.scheduled_time = Some(SystemTime::now() + Duration::from_secs(600));
        let (replaced, changes) = cache.record_show(&mut options);
        // No show was tried, so whether one may have happened is never asked.
        let result = show_or_schedule(
            options,
            true,
            || Err(Error::PermissionDenied),
            |_| unreachable!(),
            || unreachable!(),
            || cache.undo_show("a", replaced, changes),
        );
        assert!(matches!(result, Err(Error::PermissionDenied)));
        assert_eq!(cache.entries, before);
    }
}
