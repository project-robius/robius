/* This file is compiled by build.rs. */

package robius.notifications;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Person;
import android.content.Context;
import android.os.Build;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.Looper;
import android.os.PowerManager;
import android.os.SystemClock;
import android.service.notification.StatusBarNotification;
import android.text.TextUtils;
import android.util.Log;

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collection;
import java.util.HashMap;
import java.util.HashSet;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.Random;
import java.util.concurrent.ConcurrentHashMap;

/*
 * Hands notifications to NotificationManager on one thread, in the order the app made its calls,
 * spaced under Android's limit of 5 a second, and making room at its cap of 50 (or 25) showing.
 */
final class PostQueue {
    /* NMS's rate limit is 5 per second: 200 ms apart, plus 50 ms for binder jitter. */
    private static final long NOTIFY_SPACING_MS = 250;
    /*
     * NMS's MAX_PACKAGE_NOTIFICATIONS, which was lower on Android 10 and 11, minus one for the
     * summary the system groups ours under.
     */
    private static final int MAX_RECORDS =
            (Build.VERSION.SDK_INT == 29 || Build.VERSION.SDK_INT == 30 ? 25 : 50) - 1;
    /*
     * NMS applies posts and cancels on its own thread, in the order they were made, so for a while
     * its list can miss the latest ones. A post it holds for its assistant is listed already.
     */
    private static final long NMS_LAG_MS = 1_000;
    /*
     * How many notifications a group needs to get a summary. Snoozing a group's only notification
     * snoozes its summary too, and on Android 11 to 14, that snoozes every later one in the group.
     */
    private static final int MIN_STACK_SIZE =
            Build.VERSION.SDK_INT >= 30 && Build.VERSION.SDK_INT <= 34 ? 2 : 1;
    /*
     * Whether a summary can time out. Below Android 16, its timeout can outlive it, and would take
     * away a later summary of the group, along with everything in it.
     */
    static final boolean CAN_SUMMARY_TIME_OUT = Build.VERSION.SDK_INT >= 36;
    /*
     * How old a summary can get before its group's next post renews it. Android 15 and newer can
     * remove every notification 3 days after it was last posted, and with a summary its group.
     */
    private static final long SUMMARY_RENEWAL_MS = 60 * 60 * 1_000;
    /*
     * How much longer than its group's last timeout a summary can stay. It's an empty notification
     * by then, but timeouts that move by less than this can share a summary.
     */
    private static final long SUMMARY_LINGER_MS = 1_000;
    /* How late Android can be to end a timeout. */
    private static final long TIMEOUT_LAG_MS = 60_000;
    /* A timeout far enough away to never matter. */
    private static final long FAR_TIMEOUT_MS = 365L * 24 * 60 * 60 * 1_000;
    /* Each notify's own number, since a status update keeps the post number. */
    private static final String EXTRA_NOTIFY_NUMBER = "robius.notifications.extra.NOTIFY_NUMBER";
    /* Set on a notification that went out while the screen was off, so without a banner. */
    private static final String EXTRA_SCREEN_WAS_OFF = "robius.notifications.extra.SCREEN_WAS_OFF";
    /* The longest a banner stays up, going by Android's accessibility settings. */
    private static final long MAX_BANNER_MS = 120_000;

    private static final Object lock = new Object();
    /* Guarded by `lock`. */
    private static final ArrayList<Entry> entries = new ArrayList<Entry>();
    /* The waiting post for each key that a newer post for the same key can still merge into. */
    private static final HashMap<String, PostEntry> mergeable = new HashMap<String, PostEntry>();
    private static Handler handler;
    private static Context context;
    /*
     * What's showing by key, as far as we know: null until first read. Only changed on the queue's
     * thread, while a removal notice checks it from another.
     */
    private static volatile ConcurrentHashMap<String, Record> records;

    /* Only used on the queue's thread. */
    private static long lastNotifyAt = Long.MIN_VALUE / 2;
    /* Our own changes that NMS may not have applied yet, oldest first. */
    private static final ArrayDeque<Change> changes = new ArrayDeque<Change>();
    /* NMS's own list at the latest read, by key. */
    private static HashMap<String, Record> listed = new HashMap<String, Record>();
    /*
     * When the latest timeout with each key ends. Below Android 16, NMS then removes whatever has
     * the key, even if the notification with the timeout is long gone.
     */
    private static final HashMap<String, Long> timeouts = new HashMap<String, Long>();
    /* The next notify's number, from a random start so an earlier run's can't match. */
    private static long nextNotifyNumber = new Random().nextLong();
    /* Whether one of our group summaries may be showing; false spares the prune its binder call. */
    private static boolean summariesMayExist = true;
    private static final Runnable drain = PostQueue::drain;
    private static final Runnable delayedPrune = () -> runCaught(() -> prune(manager()));

    private PostQueue() {}

    static void start(Context appContext) {
        synchronized (lock) {
            if (handler != null) {
                return;
            }
            context = appContext;
            HandlerThread thread = new HandlerThread("robius-notifications-posts");
            thread.start();
            handler = new Handler(thread.getLooper());
        }
    }

    /*
     * Queues `post`, or merges it into a waiting post for the same notification, in its place.
     * Rust's `callback`, unless it's 0, goes with it. It's added last, and the drain can't take
     * the post before the lock is free, so a throw leaves the callback with the caller.
     */
    static void post(Post post, long callback) {
        synchronized (lock) {
            requireStarted();
            PostEntry waiting = mergeable.get(post.key());
            // A post for another channel goes after the waiting one, so each shows in its own.
            if (waiting != null && waiting.post.channelId.equals(post.channelId)) {
                Post older = waiting.post;
                waiting.post = older.merge(post);
                MessageImages.dequeue(older.builder);
                waiting.post.addCallback(callback);
                return;
            }
            PostEntry entry = new PostEntry(post);
            entries.add(entry);
            mergeable.put(post.key(), entry);
            wake();
            post.addCallback(callback);
        }
    }

    /* Re-posts notification `tag` with the reply and status, or shows `notice` if it's gone. */
    static void updateAfterReply(String tag, String reply, String status, Post notice) {
        synchronized (lock) {
            requireStarted();
            entries.add(new StatusEntry(tag, reply, status, notice));
            stopMerging(tag, notice);
            wake();
        }
    }

    /*
     * Like `updateAfterReply`, for the unfinished notice when the OS takes the app's time back. It
     * goes ahead of anything that doesn't concern it, so it's out before the process is frozen.
     */
    static void postUnfinished(String tag, String status, Post notice) {
        synchronized (lock) {
            requireStarted();
            int at = 0;
            for (int i = 0; i < entries.size(); i++) {
                Entry entry = entries.get(i);
                boolean concernsTag = tag != null && entry.concerns(tag);
                if (concernsTag || (notice != null && entry.concerns(notice.tag))) {
                    at = i + 1;
                }
            }
            entries.add(at, new StatusEntry(tag, null, status, notice));
            stopMerging(tag, notice);
            wake();
        }
    }

    /*
     * Cancels notification `tag` right away, without waiting for the posts ahead of it. It only
     * waits for a status update of the same notification, which has to land first.
     */
    static void cancel(String tag) {
        ArrayList<Post> dropped = new ArrayList<Post>();
        synchronized (lock) {
            requireStarted();
            int at = 0;
            for (int i = 0; i < entries.size(); i++) {
                if (entries.get(i) instanceof StatusEntry && entries.get(i).concerns(tag)) {
                    at = i + 1;
                }
            }
            // A waiting post after that point would only be taken back by this cancel.
            String key = Post.key(Post.NOTIFICATION_ID, tag);
            for (int i = entries.size() - 1; i >= at; i--) {
                Entry entry = entries.get(i);
                if (entry instanceof PostEntry && ((PostEntry) entry).post.key().equals(key)) {
                    Post post = ((PostEntry) entry).post;
                    MessageImages.dequeue(post.builder);
                    dropped.add(post);
                    entries.remove(i);
                }
            }
            mergeable.remove(key);
            entries.add(at, new CancelEntry(tag));
            wake();
        }
        answerDropped(dropped);
    }

    /*
     * Like `cancel`, for every notification, and then deletes the copies of message images that no
     * waiting post uses. It's called on the thread that makes them, so one made after it stays.
     */
    static void cancelAll() {
        ArrayList<Post> dropped = new ArrayList<Post>();
        synchronized (lock) {
            requireStarted();
            int at = 0;
            for (int i = 0; i < entries.size(); i++) {
                if (entries.get(i) instanceof StatusEntry) {
                    at = i + 1;
                }
            }
            for (int i = entries.size() - 1; i >= at; i--) {
                if (entries.get(i) instanceof PostEntry) {
                    Post post = ((PostEntry) entries.get(i)).post;
                    MessageImages.dequeue(post.builder);
                    dropped.add(post);
                    entries.remove(i);
                }
            }
            mergeable.clear();
            MessageImages.startCancel();
            entries.add(at, new CancelAllEntry());
            wake();
        }
        answerDropped(dropped);
    }

    /* The shows of posts a later call took back before they went out were fine all the same. */
    private static void answerDropped(List<Post> dropped) {
        for (Post post : dropped) {
            post.answer(null);
        }
    }

    /*
     * A tap or dismissal removed post `postNumber` of notification `tag`. Returns false if a newer
     * post of ours replaced that one, so the notification still shows.
     */
    static boolean handleRemoval(String tag, long postNumber) {
        String key = Post.key(Post.NOTIFICATION_ID, tag);
        boolean isLatest = isLatestPost(key, postNumber);
        synchronized (lock) {
            requireStarted();
            handler.post(() -> runCaught(() -> {
                // Checked again here, since a newer post may have gone out in the meantime.
                if (isLatestPost(key, postNumber)) {
                    if (records != null) {
                        records.remove(key);
                    }
                    addChange(new Change(key, null, null));
                }
                prune(manager());
            }));
            // Once our own recent posts have aged out of the overlay, NMS's list has the last word.
            pruneLater();
        }
        return isLatest;
    }

    /* Runs `task` on the queue's thread soon, outside the queue's order. */
    static void runInBackground(Runnable task) {
        synchronized (lock) {
            requireStarted();
            handler.post(() -> runCaught(task));
        }
    }

    /* Removes a conversation's shortcuts and channels, or every conversation's for a null id. */
    static void removeConversation(String conversationId) {
        synchronized (lock) {
            requireStarted();
            entries.add(new RemoveConversationEntry(conversationId));
            // Later posts go after it, so one that shows the conversation again can't go out first.
            mergeable.clear();
            wake();
        }
    }

    /* Runs the Rust `callback` once everything queued before it was handed to NMS. */
    static void runAfterQueued(long callback) {
        synchronized (lock) {
            requireStarted();
            entries.add(new BarrierEntry(callback));
            wake();
        }
    }

    /*
     * The ids of the app's notifications that are showing. On the queue's thread, behind a barrier,
     * that counts every post and cancel made before it.
     */
    static String[] getActiveNotificationIds() {
        boolean isQueueThread;
        synchronized (lock) {
            isQueueThread = handler != null && handler.getLooper() == Looper.myLooper();
        }
        Collection<Record> showing;
        if (isQueueThread) {
            readRecords(manager());
            showing = records.values();
        } else {
            showing = new ArrayList<Record>();
            StatusBarNotification[] active = manager().getActiveNotifications();
            if (active != null) {
                for (StatusBarNotification sbn : active) {
                    showing.add(Record.of(sbn));
                }
            }
        }
        ArrayList<String> ids = new ArrayList<String>();
        for (Record record : showing) {
            if (record.isAppNotification()) {
                ids.add(record.tag);
            }
        }
        return ids.toArray(new String[0]);
    }

    private static void stopMerging(String tag, Post notice) {
        // A later post goes after this one, so it lands on what this one left.
        if (tag != null) {
            mergeable.remove(Post.key(Post.NOTIFICATION_ID, tag));
        }
        if (notice != null) {
            mergeable.remove(notice.key());
        }
    }

    /* Throws before anything is queued, so a caller seeing it still owns what it passed. */
    private static void requireStarted() {
        if (handler == null) {
            throw new IllegalStateException("the notification queue hasn't started");
        }
    }

    private static void wake() {
        handler.removeCallbacks(drain);
        handler.post(drain);
    }

    private static void drain() {
        while (true) {
            Entry entry;
            synchronized (lock) {
                if (entries.isEmpty()) {
                    return;
                }
                entry = entries.get(0);
                long readyAt = lastNotifyAt + NOTIFY_SPACING_MS;
                if (entry.mayNotify() && SystemClock.uptimeMillis() < readyAt) {
                    handler.removeCallbacks(drain);
                    handler.postAtTime(drain, readyAt);
                    return;
                }
                entries.remove(0);
                if (entry instanceof PostEntry) {
                    mergeable.remove(((PostEntry) entry).post.key(), entry);
                }
            }
            runCaught(entry::run);
        }
    }

    private static void runCaught(Runnable task) {
        try {
            task.run();
        } catch (Throwable e) {
            Log.w(Notifications.TAG, "A notification call failed", e);
        }
    }

    private static NotificationManager manager() {
        return context.getSystemService(NotificationManager.class);
    }

    private static void show(Post post) {
        NotificationManager manager = manager();
        // Fresh, since Android doesn't always tell us what's gone, e.g. with a channel that the
        // user turned off.
        readRecords(manager);
        Record previous = records.get(post.key());
        if (previous == null && post.replacesOnly) {
            return;
        }
        // Right before the post, so a queued removal of the conversation can't come between them.
        if (post.conversation != null && Build.VERSION.SDK_INT >= 30) {
            Shortcuts.publish(
                    context, post.conversation[0], post.conversation[1], post.conversation[2]);
        }
        // The post's own timeout, if it has one, replaces this.
        if (hasOldTimeout(post.key(), previous)) {
            post.builder.setTimeoutAfter(FAR_TIMEOUT_MS);
        }
        boolean isScreenOn = isScreenOn();
        Notification notification = post.build(context, post.alertsOnce && previous != null
                && mustStaySilent(previous, isScreenOn));
        if (!isScreenOn) {
            notification.extras.putBoolean(EXTRA_SCREEN_WAS_OFF, true);
        }
        // Only once it's built, so a post that fails to build takes nothing away.
        if (previous == null) {
            makeRoom(manager, post.group);
        }
        notifyNow(manager, post.tag, post.id, notification,
                post.replacesOnly && isListed(post.key()));
        // It's out, whatever comes after.
        post.answer(null);
        queueSummary(post.group,
                previous == null || !TextUtils.equals(previous.group, post.group));
        // Moving to another group can leave the old group's summary with nothing to stack, once
        // NMS has applied the move.
        if (previous != null && hasSummary(previous.group)
                && !previous.group.equals(notification.getGroup())) {
            pruneLater();
        }
    }

    /* Whether an earlier timeout would still remove a new post with `key`, unless it's replaced. */
    private static boolean hasOldTimeout(String key, Record previous) {
        if (Build.VERSION.SDK_INT >= 36) {
            return false;
        }
        long now = SystemClock.elapsedRealtime();
        timeouts.values().removeIf(timeoutAt -> now - timeoutAt > TIMEOUT_LAG_MS);
        // An earlier run of the app may have posted `previous`.
        return timeouts.containsKey(key) || (previous != null && previous.timeoutAt >= 0);
    }

    /*
     * Whether a quiet update of `previous` has to be silent, since Android shows a banner even for
     * a quiet one if the notification has had none so far, e.g., due to Do Not Disturb. It isn't
     * always silent, as that would cut short a banner that's up, or the screen lighting up for it.
     */
    private static boolean mustStaySilent(Record previous, boolean isScreenOn) {
        return previous.isSilent || (previous.wasScreenOff && isScreenOn)
                || System.currentTimeMillis() - previous.postTime > MAX_BANNER_MS;
    }

    private static boolean isScreenOn() {
        return context.getSystemService(PowerManager.class).isInteractive();
    }

    /*
     * Queues a look at the group's summary, ahead of the rest. One that's missing only goes out for
     * a notification that's new in the group: NMS doesn't tell us which of the others are snoozed,
     * and a summary with nothing to stack is an empty notification.
     */
    private static void queueSummary(String group, boolean hasNew) {
        if (!hasSummary(group)) {
            return;
        }
        synchronized (lock) {
            for (int i = entries.size() - 1; i >= 0; i--) {
                Entry entry = entries.get(i);
                if (entry instanceof SummaryEntry && ((SummaryEntry) entry).group.equals(group)) {
                    hasNew |= ((SummaryEntry) entry).hasNew;
                    entries.remove(i);
                }
            }
            entries.add(0, new SummaryEntry(group, hasNew));
            wake();
        }
    }

    /*
     * Posts the group's summary, unless the one showing still fits. Android treats the whole stack
     * like its summary, so that goes in the most important channel in the group (or a loud
     * notification may get no status bar icon), is as visible on the lock screen as the most
     * visible of them (or it hides them all), is as recent as the newest of them (or Android 8 and
     * 9 sort them all lower), and times out when the last of them does, if it can.
     */
    private static void showSummary(String group, boolean hasNew) {
        NotificationManager manager = manager();
        readRecords(manager);
        Record showing = null;
        int count = 0;
        Record only = null;
        HashSet<String> channelIds = new HashSet<String>();
        int visibility = Notification.VISIBILITY_SECRET;
        long when = 0;
        long timeoutAt = CAN_SUMMARY_TIME_OUT ? 0 : -1;
        boolean isAnyUnlisted = false;
        boolean isMerged = false;
        for (Record record : records.values()) {
            if (!group.equals(record.group)) {
                continue;
            }
            if (record.isSummary) {
                showing = record;
                continue;
            }
            if (!listed.containsKey(record.key())) {
                isAnyUnlisted = true;
                continue;
            }
            isMerged |= record.isMerged;
            count++;
            only = count == 1 ? record : null;
            channelIds.add(record.channelId);
            visibility = Math.max(visibility, record.visibility);
            when = Math.max(when, record.when);
            timeoutAt = timeoutAt < 0 || record.timeoutAt < 0
                    ? -1
                    : Math.max(timeoutAt, record.timeoutAt);
        }
        // Either NMS lags behind, or it won't show it, e.g. in a channel that's turned off.
        if (isAnyUnlisted) {
            handler.postDelayed(() -> queueSummary(group, hasNew), NMS_LAG_MS);
        }
        if (showing != null && showing.isConverted) {
            prune(manager);
            showing = null;
        }
        // A group that Android merged with the app's other small ones stays there, or it would go
        // back and forth. The default one takes its own back, since conversations don't get merged.
        boolean staysMerged = isMerged && !group.equals(Post.DEFAULT_GROUP);
        if (count == 0 || (showing == null
                && (!hasNew || count < MIN_STACK_SIZE || staysMerged))) {
            return;
        }
        // Among equals, it stays in the channel it's in.
        String channelId = showing != null && channelIds.contains(showing.channelId)
                ? showing.channelId
                : channelIds.iterator().next();
        if (channelIds.size() > 1) {
            int importance = getImportance(manager, channelId);
            for (String other : channelIds) {
                int otherImportance = getImportance(manager, other);
                if (otherImportance > importance) {
                    channelId = other;
                    importance = otherImportance;
                }
            }
        }
        long latestTimeoutAt = timeoutAt < 0 ? -1 : timeoutAt + SUMMARY_LINGER_MS;
        long onlyNumber = only != null ? only.postNumber : 0;
        if (showing != null && channelId.equals(showing.channelId)
                && visibility == showing.visibility
                && (onlyNumber != 0) == (showing.postNumber != 0)
                && showing.timeoutAt >= timeoutAt && showing.timeoutAt <= latestTimeoutAt) {
            long age = Math.abs(System.currentTimeMillis() - showing.postTime);
            if (showing.when >= when && showing.postNumber == onlyNumber
                    && age < SUMMARY_RENEWAL_MS) {
                return;
            }
            // A newer time or tap can wait, so a burst of notifications takes no longer to go out.
            if (postponeSummary(group, hasNew)) {
                return;
            }
        }
        Notification summary = Post.buildSummary(
                context, group, channelId, visibility, when, latestTimeoutAt, only);
        if (showing == null) {
            makeRoom(manager, group);
            // Making room may have taken the group's last notification.
            if (!hasMembers(group)) {
                return;
            }
        }
        notifyNow(manager, Post.SUMMARY_TAG_PREFIX + group,
                showing != null ? showing.id : newSummaryId(), summary, false);
        summariesMayExist = true;
    }

    /*
     * A new one each time on Android 16 and newer: those can take away a summary that's left with
     * nothing to stack, and then hide whatever is posted at its id.
     */
    private static int newSummaryId() {
        return Build.VERSION.SDK_INT >= 36
                ? Post.SUMMARY_ID + (int) (System.currentTimeMillis() / 1_000 % 1_000_000_000)
                : Post.SUMMARY_ID;
    }

    /* Queues another look at the group's summary behind what's waiting, unless nothing is. */
    private static boolean postponeSummary(String group, boolean hasNew) {
        synchronized (lock) {
            for (Entry entry : entries) {
                if (!(entry instanceof SummaryEntry)) {
                    entries.add(new SummaryEntry(group, hasNew));
                    return true;
                }
            }
            return false;
        }
    }

    /* `IMPORTANCE_NONE` for a channel that's gone. */
    private static int getImportance(NotificationManager manager, String channelId) {
        NotificationChannel channel = manager.getNotificationChannel(channelId);
        return channel != null ? channel.getImportance() : NotificationManager.IMPORTANCE_NONE;
    }

    /* Prunes once NMS's own list has caught up with everything we and the user did until now. */
    private static void pruneLater() {
        handler.removeCallbacks(delayedPrune);
        handler.postAtTime(delayedPrune, SystemClock.uptimeMillis() + NMS_LAG_MS);
    }

    private static void showStatus(
            String tag, CharSequence reply, CharSequence status, Post notice) {
        NotificationManager manager = manager();
        Notification showing = tag != null ? findShowing(manager, tag) : null;
        if (showing == null) {
            // The status has nowhere to go, so the notice says it instead.
            if (notice != null) {
                show(notice);
            }
            return;
        }
        Notification.Builder builder = Notification.Builder.recoverBuilder(context, showing);
        if (reply != null) {
            addReply(builder, reply);
        }
        builder.setSubText(status);
        builder.setOnlyAlertOnce(true);
        String key = Post.key(Post.NOTIFICATION_ID, tag);
        if (mustStaySilent(records.get(key), isScreenOn())) {
            Post.silence(builder, showing.getGroup());
        }
        // NMS counts a timeout from each post, so this keeps it ending when the delete intent says.
        long timeoutAt = showing.extras.getLong(InteractionIntents.EXTRA_TIMEOUT_AT, -1);
        if (timeoutAt >= 0) {
            builder.setTimeoutAfter(Math.max(1, timeoutAt - SystemClock.elapsedRealtime()));
        }
        notifyNow(manager, tag, Post.NOTIFICATION_ID, builder.build(), isListed(key));
        queueSummary(showing.getGroup(), false);
    }

    /* Adds the user's reply as their own message, unless it's already the newest one. */
    private static void addReply(Notification.Builder builder, CharSequence reply) {
        if (Build.VERSION.SDK_INT >= 28) {
            Notification.Style style = builder.getStyle();
            if (style instanceof Notification.MessagingStyle) {
                Notification.MessagingStyle messaging = (Notification.MessagingStyle) style;
                List<Notification.MessagingStyle.Message> messages = messaging.getMessages();
                Notification.MessagingStyle.Message newest =
                        messages.isEmpty() ? null : messages.get(messages.size() - 1);
                // The app passes the reply again after a failed send.
                boolean isNewest = newest != null && newest.getSenderPerson() == null
                        && TextUtils.equals(newest.getText(), reply);
                if (!isNewest) {
                    messaging.addMessage(reply, System.currentTimeMillis(), (Person) null);
                }
                return;
            }
        }
        // Android 8.x can't read the recovered style back, and other styles have no messages.
        builder.setRemoteInputHistory(new CharSequence[] { reply });
    }

    /* The notification showing with this tag, counting our own changes NMS may not have applied. */
    private static Notification findShowing(NotificationManager manager, String tag) {
        String key = Post.key(Post.NOTIFICATION_ID, tag);
        // Fresh, since the user may have removed it even right after our latest post.
        StatusBarNotification[] active = readRecords(manager);
        if (!records.containsKey(key)) {
            return null;
        }
        for (Iterator<Change> recent = changes.descendingIterator(); recent.hasNext(); ) {
            Change change = recent.next();
            if (change.key == null || change.key.equals(key)) {
                return change.notification;
            }
        }
        if (active != null) {
            for (StatusBarNotification sbn : active) {
                if (sbn.getId() == Post.NOTIFICATION_ID && tag.equals(sbn.getTag())) {
                    return sbn.getNotification();
                }
            }
        }
        return null;
    }

    /*
     * Whether the latest read found `key` in NMS's own list with every removal of ours before it
     * applied. NMS lists it through an update then, so a later read without it means a removal.
     */
    private static boolean isListed(String key) {
        if (!listed.containsKey(key)) {
            return false;
        }
        // NMS applies our calls in order, so a listed post had every removal before it applied.
        for (Iterator<Change> recent = changes.descendingIterator(); recent.hasNext(); ) {
            Change change = recent.next();
            boolean concernsKey = change.key == null || change.key.equals(key);
            if (concernsKey && (change.record == null || change.isListed)) {
                return change.isListed;
            }
        }
        return true;
    }

    /* Whether `postNumber` is the latest post with this key that we know of, or we know of none. */
    private static boolean isLatestPost(String key, long postNumber) {
        Map<String, Record> known = records;
        Record record = known != null ? known.get(key) : null;
        return record == null || record.postNumber == postNumber;
    }

    private static void notifyNow(NotificationManager manager, String tag, int id,
            Notification notification, boolean isListed) {
        notification.extras.putLong(EXTRA_NOTIFY_NUMBER, nextNotifyNumber++);
        manager.notify(tag, id, notification);
        lastNotifyAt = SystemClock.uptimeMillis();
        Record record = new Record(tag, id, notification, null, System.currentTimeMillis());
        Record previous = records != null ? records.put(record.key(), record) : null;
        Change change = new Change(record.key(), record, notification);
        change.isListed = isListed;
        if (previous != null && !TextUtils.equals(previous.group, record.group)) {
            change.leftGroup = previous.group;
        }
        addChange(change);
        if (Build.VERSION.SDK_INT < 36 && record.timeoutAt >= 0) {
            timeouts.put(record.key(), record.timeoutAt);
        }
    }

    /*
     * At the cap, takes away the least recently posted notification that isn't persistent. Comes
     * right after a read, so what the user swiped away doesn't count.
     */
    private static void makeRoom(NotificationManager manager, String joining) {
        if (records.size() < MAX_RECORDS) {
            return;
        }
        boolean wasGrouped = false;
        while (records.size() >= MAX_RECORDS) {
            Record oldest = null;
            for (Record record : records.values()) {
                if (record.isAppNotification() && !record.isPersistent
                        && (oldest == null || record.postTime < oldest.postTime)) {
                    oldest = record;
                }
            }
            if (oldest == null) {
                break;
            }
            manager.cancel(oldest.tag, Post.NOTIFICATION_ID);
            records.remove(oldest.key());
            addChange(new Change(oldest.key(), null, null));
            wasGrouped |= hasSummary(oldest.group);
        }
        if (wasGrouped) {
            prune(manager, joining);
        }
    }

    /*
     * Cancels our group summaries that have nothing left to stack, or can't stack anymore, and
     * queues a look at the others, which may not fit what's left.
     */
    private static void prune(NotificationManager manager) {
        prune(manager, null);
    }

    /*
     * Like `prune(manager)`, with group `joining` counted as live: the post joining it isn't in
     * `records` yet, and its summary would only be posted again behind it, which at the cap makes
     * room once more and can take that post.
     */
    private static void prune(NotificationManager manager, String joining) {
        if (!summariesMayExist) {
            return;
        }
        readRecords(manager);
        HashSet<String> liveGroups = new HashSet<String>();
        if (joining != null) {
            liveGroups.add(joining);
        }
        for (Record record : records.values()) {
            if (!record.isSummary && record.group != null) {
                liveGroups.add(record.group);
            }
        }
        // NMS may not have applied a move out of a group yet, and cancelling that group's summary
        // would cancel the moved notification with it. Its list doesn't tell, since a post that it
        // holds is in there already.
        for (Change change : changes) {
            if (change.leftGroup != null) {
                liveGroups.add(change.leftGroup);
            }
        }
        boolean isAnyLeft = false;
        for (Record record : new ArrayList<Record>(records.values())) {
            if (!record.isOurSummary()) {
                continue;
            }
            if (liveGroups.contains(record.group) && !record.isConverted) {
                isAnyLeft = true;
                queueSummary(record.group, false);
                continue;
            }
            manager.cancel(record.tag, record.id);
            records.remove(record.key());
            addChange(new Change(record.key(), null, null));
        }
        summariesMayExist = isAnyLeft;
    }

    private static boolean hasSummary(String group) {
        return group != null && !group.equals(Post.SILENT_GROUP);
    }

    /* Whether a notification that isn't a summary is in `group`, as far as we know. */
    private static boolean hasMembers(String group) {
        for (Record record : records.values()) {
            if (!record.isSummary && group.equals(record.group)) {
                return true;
            }
        }
        return false;
    }

    /*
     * Reads what's showing, with our own latest changes on top, since NMS may lag behind them, and
     * notes which of our posts NMS lists by now. Returns NMS's own list, or null.
     */
    private static StatusBarNotification[] readRecords(NotificationManager manager) {
        StatusBarNotification[] active = manager.getActiveNotifications();
        listed = new HashMap<String, Record>();
        if (active != null) {
            for (StatusBarNotification sbn : active) {
                Record record = Record.of(sbn);
                listed.put(record.key(), record);
            }
        }
        ConcurrentHashMap<String, Record> fresh = new ConcurrentHashMap<String, Record>(listed);
        dropOldChanges();
        for (Change change : changes) {
            Record shown = change.key != null ? listed.get(change.key) : null;
            if (change.record != null && shown != null
                    && shown.notifyNumber == change.record.notifyNumber) {
                change.isListed = true;
            }
            if (change.key == null) {
                fresh.clear();
            } else if (change.record == null || (change.isListed && shown == null)) {
                // NMS lists a post it took until it's removed, so a listed one it lacks is gone.
                fresh.remove(change.key);
            } else {
                fresh.put(change.key, change.record);
            }
        }
        records = fresh;
        return active;
    }

    private static void addChange(Change change) {
        dropOldChanges();
        changes.addLast(change);
    }

    private static void dropOldChanges() {
        long now = SystemClock.uptimeMillis();
        while (!changes.isEmpty() && now - changes.peekFirst().at >= NMS_LAG_MS) {
            changes.removeFirst();
        }
    }

    /* One notification of the app's, as NMS or our own posts describe it. */
    static final class Record {
        final String tag;
        final int id;
        final String group;
        final String channelId;
        /* What a tap on it does, or null. */
        final PendingIntent contentIntent;
        final boolean isAutoCancel;
        final boolean isSilent;
        /* Whether the screen was off when it went out. */
        final boolean wasScreenOff;
        /* How much of it the lock screen may show: the higher, the more. */
        final int visibility;
        /* The time it shows, in wall-clock ms, which Android also sorts it by. */
        final long when;
        final boolean isPersistent;
        final boolean isSummary;
        /*
         * Whether it's a summary of ours that Android 16 or newer turned into an ordinary
         * notification, since it had nothing to stack. It stays one when it's posted again.
         */
        final boolean isConverted;
        /* Whether Android 16 or newer moved it to a stack it made of the app's small groups. */
        final boolean isMerged;
        /* When it times out, in the time of `elapsedRealtime`, or -1 for never. */
        final long timeoutAt;
        /* Wall-clock ms of the latest post. */
        final long postTime;
        /* The number the latest post's tap and delete intents carry, or 0 for none. */
        final long postNumber;
        /* The latest notify's own number, or 0 for none. */
        final long notifyNumber;

        /* `groupKey` is the one NMS has it in, or null for a post of ours. */
        Record(String tag, int id, Notification notification, String groupKey, long postTime) {
            int flags = notification.flags;
            int persistentFlags =
                    Notification.FLAG_ONGOING_EVENT | Notification.FLAG_FOREGROUND_SERVICE;
            this.tag = tag;
            this.id = id;
            this.group = notification.getGroup();
            this.channelId = notification.getChannelId();
            this.contentIntent = notification.contentIntent;
            this.isAutoCancel = (flags & Notification.FLAG_AUTO_CANCEL) != 0;
            this.isSilent =
                    notification.getGroupAlertBehavior() == Notification.GROUP_ALERT_SUMMARY;
            this.wasScreenOff = notification.extras.getBoolean(EXTRA_SCREEN_WAS_OFF);
            this.visibility = notification.visibility;
            this.when = notification.when;
            this.isPersistent = (flags & persistentFlags) != 0;
            boolean isMarked = (flags & Notification.FLAG_GROUP_SUMMARY) != 0;
            this.isConverted = isOurSummary() && !isMarked;
            this.isSummary = isMarked || isConverted;
            this.isMerged = group != null && groupKey != null
                    && !groupKey.endsWith("|g:" + group);
            this.timeoutAt = notification.extras.getLong(InteractionIntents.EXTRA_TIMEOUT_AT, -1);
            this.postTime = postTime;
            this.postNumber = notification.extras.getLong(InteractionIntents.EXTRA_POST_NUMBER, 0);
            this.notifyNumber = notification.extras.getLong(EXTRA_NOTIFY_NUMBER, 0);
        }

        static Record of(StatusBarNotification sbn) {
            return new Record(sbn.getTag(), sbn.getId(), sbn.getNotification(), sbn.getGroupKey(),
                    sbn.getPostTime());
        }

        String key() {
            return Post.key(id, tag);
        }

        boolean isOurSummary() {
            return id >= Post.SUMMARY_ID && tag != null
                    && tag.startsWith(Post.SUMMARY_TAG_PREFIX);
        }

        /* One the app showed, rather than a summary, ours or the system's. */
        boolean isAppNotification() {
            return id == Post.NOTIFICATION_ID && tag != null && !isSummary;
        }
    }

    /* A post or removal of ours, or a cancel of everything for a null key. */
    private static final class Change {
        final long at = SystemClock.uptimeMillis();
        final String key;
        /* What's showing after the change: null when it removed. */
        final Record record;
        final Notification notification;
        /*
         * Whether a read found this post in NMS's own list, or, for a replace-only post or status
         * update, found its key right before it with no removal of ours pending. NMS keeps
         * listing it through updates until a removal, so a read without the key means it's gone.
         * Any other post starts unlisted, so one removed before a read listed it, whether new or
         * a re-show, still counts as showing for NMS_LAG_MS.
         */
        boolean isListed;
        /* The group that this post took its notification out of, or null. */
        String leftGroup;

        Change(String key, Record record, Notification notification) {
            this.key = key;
            this.record = record;
            this.notification = notification;
        }
    }

    private abstract static class Entry {
        /* Whether it may call notify(), so it waits its turn under the rate limit. */
        boolean mayNotify() {
            return false;
        }

        /* Whether it shows or removes the app's notification with this tag. */
        boolean concerns(String tag) {
            return false;
        }

        abstract void run();
    }

    private static final class PostEntry extends Entry {
        /* Merged into while it waits, under `lock`. */
        Post post;

        PostEntry(Post post) {
            this.post = post;
        }

        @Override
        boolean mayNotify() {
            return true;
        }

        @Override
        boolean concerns(String tag) {
            Post current = post;
            return current.id == Post.NOTIFICATION_ID && current.tag.equals(tag);
        }

        @Override
        void run() {
            Post current;
            synchronized (lock) {
                current = post;
            }
            try {
                MessageImages.dequeue(current.builder);
                show(current);
            } catch (RuntimeException | Error e) {
                current.answer(e);
                throw e;
            }
            // Out, or a replace-only post with nothing to replace.
            current.answer(null);
        }
    }

    private static final class SummaryEntry extends Entry {
        final String group;
        /* Whether it's for a notification that's new in the group. */
        final boolean hasNew;

        SummaryEntry(String group, boolean hasNew) {
            this.group = group;
            this.hasNew = hasNew;
        }

        @Override
        boolean mayNotify() {
            return true;
        }

        @Override
        void run() {
            showSummary(group, hasNew);
        }
    }

    private static final class StatusEntry extends Entry {
        final String tag;
        final String reply;
        final String status;
        final Post notice;

        StatusEntry(String tag, String reply, String status, Post notice) {
            this.tag = tag;
            this.reply = reply;
            this.status = status;
            this.notice = notice;
        }

        @Override
        boolean mayNotify() {
            return true;
        }

        @Override
        boolean concerns(String other) {
            return other.equals(tag) || (notice != null && other.equals(notice.tag));
        }

        @Override
        void run() {
            if (notice != null) {
                MessageImages.dequeue(notice.builder);
            }
            showStatus(tag, reply, status, notice);
        }
    }

    private static final class CancelEntry extends Entry {
        final String tag;

        CancelEntry(String tag) {
            this.tag = tag;
        }

        @Override
        boolean concerns(String other) {
            return other.equals(tag);
        }

        /* Cancels the notification, then its group's summary if it was the last one in it. */
        @Override
        void run() {
            NotificationManager manager = manager();
            manager.cancel(tag, Post.NOTIFICATION_ID);
            if (records == null) {
                readRecords(manager);
            }
            String key = Post.key(Post.NOTIFICATION_ID, tag);
            Record record = records.remove(key);
            addChange(new Change(key, null, null));
            // One we don't know of may have been in a group too.
            if (record == null || hasSummary(record.group)) {
                prune(manager);
            }
        }
    }

    private static final class CancelAllEntry extends Entry {
        @Override
        boolean concerns(String tag) {
            return true;
        }

        @Override
        void run() {
            manager().cancelAll();
            records = new ConcurrentHashMap<String, Record>();
            addChange(new Change(null, null, null));
            summariesMayExist = false;
            // Nothing shows a copy now, so only the posts still waiting to go out keep theirs.
            MessageImages.deleteUnused(context);
        }
    }

    private static final class RemoveConversationEntry extends Entry {
        final String conversationId;

        RemoveConversationEntry(String conversationId) {
            this.conversationId = conversationId;
        }

        @Override
        void run() {
            Shortcuts.remove(context, conversationId);
        }
    }

    private static final class BarrierEntry extends Entry {
        final long callback;

        BarrierEntry(long callback) {
            this.callback = callback;
        }

        @Override
        void run() {
            Notifications.rustRunCallback(callback);
        }
    }
}
