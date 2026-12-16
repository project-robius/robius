/* This file is compiled by build.rs. */

package robius.notifications;

import android.app.Notification;
import android.content.Context;

import java.util.Arrays;

/* A notification ready to hand to NotificationManager, and how strongly it alerts. */
final class Post {
    private static final long[] NO_CALLBACKS = new long[0];

    /* App notifications are posted at id 0, under their own id as the tag. */
    static final int NOTIFICATION_ID = 0;
    /* Our group summaries are posted at id 1, so no app id can be mistaken for one. */
    static final int SUMMARY_ID = 1;
    static final String SUMMARY_TAG_PREFIX = "robius.notifications.summary:";
    /* Silent notifications without a group of their own go here; it never gets a summary. */
    static final String SILENT_GROUP = "robius.notifications.silent";

    final String tag;
    final int id;
    final Notification.Builder builder;
    /* Null for a summary. */
    final Interactions interactions;
    /* {id, name, icon path} of the conversation whose shortcut goes out with it, or null. */
    final String[] conversation;
    /* The group the app set, or null. */
    final String group;
    final boolean isPersistent;
    final boolean isSummary;
    final String channelId;
    final boolean isSilent;
    final boolean alertsOnce;
    /* Only replaces a notification that's still showing, and shows nothing otherwise. */
    final boolean replacesOnly;
    /*
     * The Rust callbacks of the shows it carries, merged ones included, until they're answered.
     * Changed under the queue's lock, or once the post left the queue.
     */
    private long[] callbacks = NO_CALLBACKS;

    Post(String tag, int id, Notification.Builder builder, Interactions interactions,
            String[] conversation, String group, boolean isPersistent, boolean isSummary,
            String channelId, boolean isSilent, boolean alertsOnce, boolean replacesOnly) {
        this.tag = tag;
        this.id = id;
        this.builder = builder;
        this.interactions = interactions;
        this.conversation = conversation;
        this.group = group;
        this.isPersistent = isPersistent;
        this.isSummary = isSummary;
        this.channelId = channelId;
        this.isSilent = isSilent;
        this.alertsOnce = alertsOnce;
        this.replacesOnly = replacesOnly;
    }

    /* The summary that stacks a group's notifications; it never alerts by itself. */
    static Post summary(Context context, String group, String channelId) {
        Notification.Builder builder = new Notification.Builder(context, channelId)
                .setGroup(group)
                .setGroupSummary(true)
                .setGroupAlertBehavior(Notification.GROUP_ALERT_CHILDREN);
        Images.setSmallIcon(context, builder);
        return new Post(SUMMARY_TAG_PREFIX + group, SUMMARY_ID, builder, null, null, group, false,
                true, channelId, false, true, false);
    }

    /* An untagged notification gets a key of its own, apart from the app id "null". */
    static String key(int id, String tag) {
        return tag == null ? Integer.toString(id) : id + ":" + tag;
    }

    String key() {
        return key(id, tag);
    }

    /*
     * `newer`'s content, alerting whenever posting both in turn would, so a quiet update can't
     * swallow the alert of a post still waiting for its turn. Both are in the same channel. It
     * alerts more in one case, since no single post's settings alert only over a showing
     * notification: a silent post that isn't replace-only, merged into a loud replace-only one
     * while nothing is showing.
     */
    Post merge(Post newer) {
        // The alert settings go as a pair, since mixing two posts' can make two quiet ones loud.
        // Once this one shows, `newer` only alerts if it does even over a showing notification.
        // A quiet replace-only one may not show at all, which leaves the alert to `newer`.
        // Taking this one's `isSilent` can also change `newer`'s group until the next post, since
        // a silent post without a group goes in the silent group.
        boolean alertsAnyway = !isSilent && !alertsOnce;
        boolean newerAlertsAnyway = !newer.isSilent && !newer.alertsOnce;
        Post alerting = newerAlertsAnyway || (replacesOnly && !alertsAnyway) ? newer : this;
        Post merged = new Post(newer.tag, newer.id, newer.builder, newer.interactions,
                newer.conversation, newer.group, newer.isPersistent, newer.isSummary,
                newer.channelId, alerting.isSilent, alerting.alertsOnce,
                replacesOnly && newer.replacesOnly);
        // Both posts' shows get the merged post's answer, and only from it.
        merged.callbacks = Arrays.copyOf(callbacks, callbacks.length + newer.callbacks.length);
        System.arraycopy(newer.callbacks, 0, merged.callbacks, callbacks.length,
                newer.callbacks.length);
        callbacks = NO_CALLBACKS;
        newer.callbacks = NO_CALLBACKS;
        return merged;
    }

    /* Adds the callback of a show, unless it's 0. */
    void addCallback(long callback) {
        if (callback != 0) {
            callbacks = Arrays.copyOf(callbacks, callbacks.length + 1);
            callbacks[callbacks.length - 1] = callback;
        }
    }

    /*
     * Tells the shows it carries how it went, only the first time: `failure` is null once it's
     * out, or when it has nothing to post.
     */
    void answer(Throwable failure) {
        long[] answered = callbacks;
        callbacks = NO_CALLBACKS;
        String error = failure != null ? failure.toString() : null;
        for (long callback : answered) {
            Notifications.rustShowCallback(callback, error);
        }
    }

    /* On the queue's thread, right before it's posted, which is when its PendingIntents are made. */
    Notification build(Context context) {
        builder.setChannelId(channelId);
        builder.setOnlyAlertOnce(alertsOnce);
        if (!isSummary) {
            if (isSilent) {
                // AndroidX's `setSilent`: a grouped notification that leaves alerting to its
                // summary, which ours never does.
                builder.setGroupAlertBehavior(Notification.GROUP_ALERT_SUMMARY);
                builder.setGroup(group != null ? group : SILENT_GROUP);
            } else {
                builder.setGroupAlertBehavior(Notification.GROUP_ALERT_ALL);
                builder.setGroup(group);
            }
        }
        if (interactions != null) {
            interactions.attach(context, builder, tag, isPersistent, group != null);
        }
        return builder.build();
    }
}
