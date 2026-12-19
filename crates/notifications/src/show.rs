//! Showing, updating and removing notifications.

use std::{
    collections::{hash_map::RandomState, HashMap},
    hash::BuildHasher,
    sync::{
        atomic::{AtomicUsize, Ordering::Relaxed},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, SystemTime},
};

use crate::{
    callback::{self, Callback},
    dispatch,
    lifetime::ProcessHold,
    lock,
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
/// What every id from [`generate_id`] starts with.
pub(crate) const GENERATED_ID_PREFIX: &str = "robius-notification-";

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

/// Moves a showing notification's progress bar without alerting again; dropped if it isn't showing
/// or a later showing of its id is scheduled. An update made while an earlier one still waits for
/// the OS thread merges into it, so only the newest shows, and one still waiting when its id is
/// shown again or cancelled is dropped.
///
/// Returns `Error::InvalidNotification` for an id without a progress bar, or one cancelled, closed
/// or whose show failed since, where the crate hears of it.
pub fn update_progress(id: &str, progress: Progress) -> Result<()> {
    sys::ensure_available()?;
    if !is_valid_notification_id(id) || !progress.is_valid() {
        return Err(Error::InvalidNotification);
    }
    lock(get_progress_cache()).record_update(id, progress, |slot| {
        dispatch::queue(move || {
            if let Err(error) = update_now(get_progress_cache(), &slot, sys::update_progress) {
                log_error!(
                    "couldn't update the progress of notification {}: {error}",
                    slot.options.id
                );
            }
        })
    })
}

/// On the OS thread: moves `slot`'s bar to the newest progress it got, unless the cache moved on
/// from its showing. `update` is the backend's call, passed in so tests can fake it.
fn update_now(
    cache: &Mutex<ProgressCache>,
    slot: &ProgressSlot,
    update: impl FnOnce(&NotificationOptions) -> Result<()>,
) -> Result<()> {
    let progress = lock(cache).take_update(slot);
    // These are the options of a later showing that isn't due yet, which mustn't show early.
    let Some(progress) = progress.filter(|_| !schedule::is_pending(&slot.options.id)) else {
        return Ok(());
    };
    let mut options = slot.options.clone();
    options.progress = Some(progress);
    update(&options)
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

/// Removes what the OS keeps about a conversation: its Android shortcut and channels, and with
/// `apple-communication` the interactions donated with its id as their group identifier. Call it
/// when the user leaves the conversation, not when they read it.
pub fn remove_conversation(conversation_id: &str) -> Result<()> {
    sys::ensure_available()?;
    if !is_valid_id(conversation_id) {
        return Err(Error::InvalidNotification);
    }
    let conversation_id = conversation_id.to_owned();
    // Progress updates made after this land after it, since on Android one that shows the
    // conversation again publishes its shortcut, which this would remove.
    let mut cache = lock(get_progress_cache());
    cache.seal_all();
    dispatch::queue(move || {
        if let Err(error) = sys::remove_conversation(&conversation_id) {
            log_error!("couldn't remove conversation {conversation_id}: {error}");
        }
    })
}

/// Like `remove_conversation`, for the whole app, even what it published outside the crate: on
/// Android every conversation shortcut it published (pinned ones are disabled) and every
/// per-conversation channel, and with `apple-communication` every interaction it donated. Call it
/// at logout. When one of several accounts logs out, call `remove_conversation` for each of its
/// conversations instead.
pub fn remove_all_conversations() -> Result<()> {
    sys::ensure_available()?;
    // As in `remove_conversation`.
    let mut cache = lock(get_progress_cache());
    cache.seal_all();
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
    let mut cache = lock(get_progress_cache());
    // Progress updates made after this land after it, so they can't merge into one before it.
    // That goes for the notice's id too, which this may show.
    cache.seal(&id);
    if let Some(notice) = &update.notice {
        cache.seal(&notice.id);
    }
    // As for a show, since the notice is one.
    let hold = update.notice.is_some().then(ProcessHold::new);
    dispatch::queue(move || {
        if let Err(error) = sys::update_after_reply(&id, update) {
            log_error!("couldn't update notification {id} after a reply: {error}");
        }
        drop(hold);
    })
}

/// Validates and cleans up a notice the crate shows on the app's behalf, which shows right away
/// and never splits.
pub(crate) fn prepare_notice(mut options: NotificationOptions) -> Result<NotificationOptions> {
    options.scheduled_time = None;
    options.message_layout = MessageLayout::Combined;
    prepare(options)
}

/// Validates and cleans up what a push shows instead, which shows right away. Its pictures that
/// can't be used are left out, since showing the push without them beats showing what came.
#[cfg_attr(not(target_vendor = "apple"), allow(dead_code))]
pub(crate) fn prepare_pushed(mut options: NotificationOptions) -> Result<NotificationOptions> {
    options.scheduled_time = None;
    let mut options = prepare(options)?;
    if let Some(image) = &options.image {
        if let Err(error) = crate::check_image_file(image) {
            log_warn!(
                "couldn't use the image of notification {}, so leaving it out: {error}",
                options.id
            );
            options.image = None;
        }
    }
    options.leave_out_unusable_message_images();
    Ok(options)
}

/// A backend saw progress notification `id` close, or the scheduler couldn't show it when due:
/// drops its progress, unless it was shown again.
pub(crate) fn remove_closed_progress(id: &str, progress_generation: u64) {
    let mut cache = lock(get_progress_cache());
    // Counted even when nothing goes, as what closed may be what a failed show would put back.
    cache.changes += 1;
    if cache.is_current(id, progress_generation) {
        cache.entries.remove(id);
    }
}

/// An id for a notification shown without one: unique in this run, and unlike any earlier run's.
pub(crate) fn generate_id() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!(
        "{GENERATED_ID_PREFIX}{:016x}-{}",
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
    let generation = options.progress_generation;
    // Keeps the process from here until the OS thread has noted the notification as open or
    // waiting (Linux), so an idle check in between can't end the process before it shows.
    let hold = ProcessHold::new();
    dispatch::submit(move || {
        // A failed show didn't happen, so the id's earlier entry comes back if nothing in the
        // cache changed since, and otherwise its own entry goes, as after a close.
        let undo_show =
            || lock(get_progress_cache()).undo_show(&shown_id, generation, replaced, changes);
        // A backend that answers once the OS has its post takes `on_shown` then.
        let mut on_shown = on_shown;
        let result = show_or_schedule(
            options,
            scheduled_in_process,
            sys::check_available,
            |options| sys::show_then(options, &mut on_shown),
            sys::show_may_have_happened,
            undo_show,
        );
        drop(hold);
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
    mut options: NotificationOptions,
    scheduled_in_process: bool,
    check_available: impl FnOnce() -> Result<()>,
    show: impl FnOnce(&NotificationOptions) -> Result<()>,
    may_have_happened: impl FnOnce() -> bool,
    undo_show: impl FnOnce(),
) -> Result<()> {
    if scheduled_in_process {
        // Its image fails it now, as it would an immediate show. No show was tried, so
        // `may_have_happened` would answer for an earlier call. Its messages' pictures are
        // checked once it's due, so one written by then still shows.
        schedule::check_image(&options)
            .and_then(|()| check_available())
            .map(|()| schedule::add(options))
            .inspect_err(|_| undo_show())
    } else {
        // Before a backend plans a split, so each message's notification is told apart by the
        // picture it really shows. One the OS schedules is checked now too, since the OS shows
        // it without the crate.
        options.leave_out_unusable_message_images();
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
        options.metadata = options.get_combined_metadata();
    }
    options.combined_metadata = Vec::new();
    Ok(options)
}

fn sanitize(mut text: String) -> String {
    sanitize_text(&mut text);
    text
}

/// The options of every notification shown or scheduled with progress, so `update_progress`
/// can re-render one with only its bar moved. Shows, updates and cancels queue their job
/// before unlocking it, so it changes in the same order the OS thread runs them. An update
/// whose showing has a job queued already only hands that job its progress.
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
    /// The key is a notification's id, and the value is the showing its updates go to.
    entries: HashMap<String, Arc<ProgressSlot>>,
    /// The `progress_generation` the latest show with progress got.
    last_generation: u64,
    /// Counts every change and every `undo_show`, so a show that fails can tell whether
    /// anything came after it.
    changes: u64,
}

/// One showing of a progress notification, shared with the update job queued for it.
struct ProgressSlot {
    options: NotificationOptions,
    /// The newest progress no job has taken yet. Only an update that finds none queues a job.
    pending: Mutex<Option<Progress>>,
}

impl ProgressSlot {
    fn new(options: NotificationOptions) -> Arc<Self> {
        Arc::new(Self {
            options,
            pending: Mutex::new(None),
        })
    }
}

impl ProgressCache {
    /// Records a show of `options`, giving one with progress the next generation. Returns the
    /// entry it replaced and the count after it, for `undo_show`.
    fn record_show(
        &mut self,
        options: &mut NotificationOptions,
    ) -> (Option<Arc<ProgressSlot>>, u64) {
        let replaced = if options.progress.is_some() {
            self.last_generation += 1;
            options.progress_generation = self.last_generation;
            self.entries
                .insert(options.id.clone(), ProgressSlot::new(options.clone()))
        } else {
            self.entries.remove(&options.id)
        };
        self.changes += 1;
        (replaced, self.changes)
    }

    /// After a show of `id` with `generation` failed, puts back the entry it replaced, unless
    /// anything came after it. Then its own entry goes instead, if it's still there, as after a
    /// close. The failure counts too, so a later show can't put back this one's entry.
    fn undo_show(
        &mut self,
        id: &str,
        generation: u64,
        replaced: Option<Arc<ProgressSlot>>,
        changes: u64,
    ) {
        if self.changes == changes {
            match replaced {
                Some(replaced) => self.entries.insert(id.to_owned(), replaced),
                None => self.entries.remove(id),
            };
        } else if self.is_current(id, generation) {
            self.entries.remove(id);
        }
        self.changes += 1;
    }

    /// Gives `id`'s showing `progress` next. Only an update that finds no progress waiting
    /// queues a job, with `queue`, so the ones before that job runs just replace what it shows.
    fn record_update(
        &mut self,
        id: &str,
        progress: Progress,
        queue: impl FnOnce(Arc<ProgressSlot>) -> Result<()>,
    ) -> Result<()> {
        let slot = self.entries.get(id).ok_or(Error::InvalidNotification)?;
        self.changes += 1;
        let mut pending = lock(&slot.pending);
        // Set only once the job is queued, so a failed queue can't leave updates waiting on it.
        if pending.is_none() {
            queue(slot.clone())?;
        }
        *pending = Some(progress);
        Ok(())
    }

    /// Gives `id`'s showing a new slot if a job is queued for its current one, so later updates
    /// queue a job of their own.
    fn seal(&mut self, id: &str) {
        if let Some(slot) = self.entries.get_mut(id) {
            if lock(&slot.pending).is_some() {
                *slot = ProgressSlot::new(slot.options.clone());
            }
        }
    }

    /// Like `seal`, for every showing.
    fn seal_all(&mut self) {
        for slot in self.entries.values_mut() {
            if lock(&slot.pending).is_some() {
                *slot = ProgressSlot::new(slot.options.clone());
            }
        }
    }

    /// Takes the progress waiting in `slot`, which only shows while the cache still has its
    /// showing for its id: not after a failed show, a cancel or a newer show. The showing is
    /// told by its generation, which a slot from `seal` keeps. An update made just before a
    /// cancel or a newer show is dropped too, so the earlier bar stays a step behind if that
    /// show waits for its time or fails.
    fn take_update(&self, slot: &ProgressSlot) -> Option<Progress> {
        // Taken either way, so a slot that a failed show puts back queues jobs again.
        let progress = lock(&slot.pending).take();
        progress.filter(|_| self.is_current(&slot.options.id, slot.options.progress_generation))
    }

    /// Whether `id`'s entry is from the show that got `generation`. One without progress has 0,
    /// which no entry has.
    fn is_current(&self, id: &str, generation: u64) -> bool {
        self.entries
            .get(id)
            .is_some_and(|slot| slot.options.progress_generation == generation)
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

    /// Each entry's id and the generation of the show it's from, in id order.
    fn list_entries(cache: &ProgressCache) -> Vec<(String, u64)> {
        let mut entries: Vec<(String, u64)> = cache
            .entries
            .iter()
            .map(|(id, slot)| (id.clone(), slot.options.progress_generation))
            .collect();
        entries.sort();
        entries
    }

    #[test]
    fn failed_progress_show_puts_back_the_entry_it_replaced() {
        let mut cache = create_cache();
        let before = list_entries(&cache);
        // An id that had no entry is left with none.
        for id in ["a", "new"] {
            let mut failed = build_options(id, "Failed", PROGRESS);
            let (replaced, changes) = cache.record_show(&mut failed);
            assert_ne!(list_entries(&cache), before);
            cache.undo_show(id, failed.progress_generation, replaced, changes);
            assert_eq!(list_entries(&cache), before);
        }
    }

    #[test]
    fn failed_show_without_progress_puts_back_the_entry_it_removed() {
        let mut cache = create_cache();
        let before = list_entries(&cache);
        let (replaced, changes) = cache.record_show(&mut build_options("a", "Failed", None));
        assert!(!cache.entries.contains_key("a"));
        cache.undo_show("a", 0, replaced, changes);
        assert_eq!(list_entries(&cache), before);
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
            // A cancel, as `cancel` makes it.
            |cache| {
                cache.entries.remove("a");
                cache.changes += 1;
            },
        ];
        for progress in [PROGRESS, None] {
            for later_change in later_changes {
                let mut cache = create_cache();
                let mut failed = build_options("a", "Failed", progress);
                let (replaced, changes) = cache.record_show(&mut failed);
                later_change(&mut cache);
                let after = list_entries(&cache);
                cache.undo_show("a", failed.progress_generation, replaced, changes);
                assert_eq!(list_entries(&cache), after);
            }
        }

        // A later show that fails too doesn't put back the entry of the failed one before it.
        let mut cache = create_cache();
        let mut first = build_options("a", "First", PROGRESS);
        let (first_replaced, first_changes) = cache.record_show(&mut first);
        let (second_replaced, second_changes) =
            cache.record_show(&mut build_options("a", "Second", None));
        let after = list_entries(&cache);
        cache.undo_show(
            "a",
            first.progress_generation,
            first_replaced,
            first_changes,
        );
        cache.undo_show("a", 0, second_replaced, second_changes);
        assert_eq!(list_entries(&cache), after);
    }

    #[test]
    fn failed_show_after_a_later_change_drops_its_own_entry() {
        for progress in [PROGRESS, None] {
            let mut cache = create_cache();
            let mut failed = build_options("a", "Failed", progress);
            let (replaced, changes) = cache.record_show(&mut failed);
            // An update, or the close of the showing it replaced, which leaves its entry alone.
            cache.changes += 1;
            cache.undo_show("a", failed.progress_generation, replaced, changes);
            // It counts as closed, so neither its entry nor the one it replaced is left.
            assert!(!cache.entries.contains_key("a"));
            assert!(cache.entries.contains_key("other"));
        }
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
        let before = list_entries(&cache);
        let mut options = build_options("a", "Scheduled", PROGRESS);
        options.scheduled_time = Some(SystemTime::now() + Duration::from_secs(600));
        let (replaced, changes) = cache.record_show(&mut options);
        let generation = options.progress_generation;
        // No show was tried, so whether one may have happened is never asked.
        let result = show_or_schedule(
            options,
            true,
            || Err(Error::PermissionDenied),
            |_| unreachable!(),
            || unreachable!(),
            || cache.undo_show("a", generation, replaced, changes),
        );
        assert!(matches!(result, Err(Error::PermissionDenied)));
        assert_eq!(list_entries(&cache), before);
    }

    #[test]
    fn scheduling_with_an_unreadable_image_fails_at_once() {
        let mut options = build_options("unreadable-image-test", "Scheduled", None);
        options.scheduled_time = Some(SystemTime::now() + Duration::from_secs(600));
        let image = format!("robius-notifications-missing-{}.png", std::process::id());
        options.image = Some(std::env::temp_dir().join(image));
        let mut is_undone = false;
        // As an immediate show would, before anything else is asked.
        let result = show_or_schedule(
            options,
            true,
            || unreachable!(),
            |_| unreachable!(),
            || unreachable!(),
            || is_undone = true,
        );
        assert!(matches!(result, Err(Error::Io(_))));
        assert!(is_undone);
        assert!(!schedule::is_pending("unreadable-image-test"));
    }

    /// Options for `id` with one message, whose picture is a file of `id`'s own that isn't there.
    fn build_options_with_missing_message_image(id: &str) -> NotificationOptions {
        let image = format!(
            "robius-notifications-missing-{id}-{}.png",
            std::process::id()
        );
        let message = Message::new(Person::new("p", "Pat"), "Hi", SystemTime::UNIX_EPOCH)
            .set_image(std::env::temp_dir().join(image));
        Notification::new()
            .set_id(id)
            .set_conversation(Conversation::new("c", "Chat"))
            .add_message(message)
            .options
    }

    #[test]
    fn show_leaves_out_a_message_image_it_cant_use() {
        let options = build_options_with_missing_message_image("message-image-test");
        let mut shown_image = None;
        let result = show_or_schedule(
            options,
            false,
            || unreachable!(),
            |options| {
                shown_image = Some(options.messages[0].image.clone());
                Ok(())
            },
            || unreachable!(),
            || unreachable!(),
        );
        assert!(result.is_ok());
        assert_eq!(shown_image, Some(None));
    }

    /// Schedules `options` in the process, as on Android and Linux.
    fn schedule_in_process(mut options: NotificationOptions) -> Result<()> {
        options.scheduled_time = Some(SystemTime::now() + Duration::from_secs(600));
        show_or_schedule(
            options,
            true,
            || Ok(()),
            |_| unreachable!(),
            || unreachable!(),
            || unreachable!(),
        )
    }

    #[test]
    fn scheduling_with_a_message_image_it_cant_use_still_schedules() {
        let options = build_options_with_missing_message_image("scheduled-message-image-test");
        let image = options.messages[0].image.clone();
        assert!(schedule_in_process(options).is_ok());
        // It keeps the picture, which may be there once it's due.
        let pending = schedule::take_pending("scheduled-message-image-test");
        assert_eq!(
            pending.map(|options| options.messages[0].image.clone()),
            Some(image)
        );
    }

    #[test]
    fn message_image_written_after_scheduling_shows_when_due() {
        let options = build_options_with_missing_message_image("written-message-image-test");
        let image = options.messages[0].image.clone().unwrap();
        schedule_in_process(options).unwrap();
        std::fs::write(&image, b"\x89PNG").unwrap();
        let pending = schedule::take_pending("written-message-image-test").unwrap();
        let mut shown_image = None;
        schedule::show_due(
            pending,
            |options| {
                shown_image = Some(options.messages[0].image.clone());
                Ok(())
            },
            || unreachable!(),
        );
        let _ = std::fs::remove_file(&image);
        assert_eq!(shown_image, Some(Some(image)));
    }

    fn determinate(current: u32) -> Progress {
        Progress::Determinate { current, total: 10 }
    }

    /// Updates `id`'s bar in `cache`, returning the slot of the job it queued, if it queued one.
    fn update(
        cache: &Mutex<ProgressCache>,
        id: &str,
        progress: Progress,
    ) -> Option<Arc<ProgressSlot>> {
        let mut queued = None;
        lock(cache)
            .record_update(id, progress, |slot| {
                queued = Some(slot);
                Ok(())
            })
            .unwrap();
        queued
    }

    /// Runs the job queued for `slot`, returning the progress it showed, if it showed any.
    fn run_job(cache: &Mutex<ProgressCache>, slot: &ProgressSlot) -> Option<Progress> {
        let mut shown = None;
        update_now(cache, slot, |options| {
            shown = options.progress;
            Ok(())
        })
        .unwrap();
        shown
    }

    #[test]
    fn updates_before_their_job_runs_merge_into_it() {
        let cache = Mutex::new(create_cache());
        let job = update(&cache, "a", determinate(1)).unwrap();
        // Another notification's updates get a job of their own.
        let other_job = update(&cache, "other", determinate(9)).unwrap();
        assert!(update(&cache, "a", determinate(2)).is_none());
        assert!(update(&cache, "a", determinate(3)).is_none());
        // One backend call, with the newest progress.
        assert_eq!(run_job(&cache, &job), Some(determinate(3)));
        assert_eq!(run_job(&cache, &other_job), Some(determinate(9)));

        // Once it ran, the next update queues a job again.
        let job = update(&cache, "a", determinate(4)).unwrap();
        assert_eq!(run_job(&cache, &job), Some(determinate(4)));
    }

    #[test]
    fn show_cancel_and_reply_update_seal_the_queued_job() {
        // A newer show's updates get a job of their own, and the one before shows nothing.
        let cache = Mutex::new(create_cache());
        let earlier = update(&cache, "a", determinate(1)).unwrap();
        lock(&cache).record_show(&mut build_options("a", "Newer", PROGRESS));
        let newer = update(&cache, "a", determinate(2)).unwrap();
        assert_eq!(run_job(&cache, &earlier), None);
        assert_eq!(run_job(&cache, &newer), Some(determinate(2)));

        // After a cancel, as `cancel` makes it, there's nothing to update.
        let earlier = update(&cache, "a", determinate(3)).unwrap();
        lock(&cache).entries.remove("a");
        let result = lock(&cache).record_update("a", determinate(4), |_| unreachable!());
        assert!(matches!(result, Err(Error::InvalidNotification)));
        assert_eq!(run_job(&cache, &earlier), None);

        // A reply update keeps the updates before it apart from the ones after it.
        let earlier = update(&cache, "other", determinate(5)).unwrap();
        lock(&cache).seal("other");
        let later = update(&cache, "other", determinate(6)).unwrap();
        assert_eq!(run_job(&cache, &earlier), Some(determinate(5)));
        assert_eq!(run_job(&cache, &later), Some(determinate(6)));

        // A conversation's removal does that for every notification.
        let earlier = update(&cache, "other", determinate(7)).unwrap();
        lock(&cache).seal_all();
        let later = update(&cache, "other", determinate(8)).unwrap();
        assert_eq!(run_job(&cache, &earlier), Some(determinate(7)));
        assert_eq!(run_job(&cache, &later), Some(determinate(8)));
    }

    #[test]
    fn job_for_a_showing_the_cache_moved_on_from_shows_nothing() {
        // An update queued before its failed show was undone.
        let cache = Mutex::new(create_cache());
        let mut failed = build_options("a", "Failed", PROGRESS);
        let (replaced, changes) = lock(&cache).record_show(&mut failed);
        let job = update(&cache, "a", determinate(1)).unwrap();
        lock(&cache).undo_show("a", failed.progress_generation, replaced, changes);
        assert_eq!(run_job(&cache, &job), None);

        // An update for the showing a failed show replaced, which comes back after the job ran.
        let cache = Mutex::new(create_cache());
        let job = update(&cache, "a", determinate(2)).unwrap();
        let mut failed = build_options("a", "Failed", PROGRESS);
        let (replaced, changes) = lock(&cache).record_show(&mut failed);
        assert_eq!(run_job(&cache, &job), None);
        lock(&cache).undo_show("a", failed.progress_generation, replaced, changes);
        // Its slot takes updates again.
        let job = update(&cache, "a", determinate(3)).unwrap();
        assert_eq!(run_job(&cache, &job), Some(determinate(3)));
    }

    #[test]
    fn job_for_a_showing_that_isnt_due_yet_shows_nothing() {
        let cache = Mutex::new(create_cache());
        let mut scheduled = build_options("not-due-test", "Scheduled", PROGRESS);
        lock(&cache).record_show(&mut scheduled);
        let job = update(&cache, "not-due-test", determinate(1)).unwrap();
        // Pending on this thread, which stands in for the OS thread.
        schedule::add_without_alarm(scheduled, SystemTime::now() + Duration::from_secs(600));
        assert_eq!(run_job(&cache, &job), None);
        // Its progress went all the same, so the next update queues a job again.
        assert!(update(&cache, "not-due-test", determinate(2)).is_some());
    }
}
