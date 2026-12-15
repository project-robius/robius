/* This file is compiled by build.rs. */

package robius.notifications;

import android.app.Notification;
import android.app.PendingIntent;
import android.app.RemoteInput;
import android.content.Context;
import android.graphics.drawable.Icon;
import android.os.Build;
import android.os.Bundle;
import android.os.SystemClock;

import java.util.ArrayList;
import java.util.Random;

/*
 * A notification's tap, buttons and removal. They only become PendingIntents right before it's
 * posted, so posts are numbered in the order they go out, a timeout counts from the post, their
 * intents carry the current secret, and a post merged into a newer one makes none.
 */
final class Interactions {
    /* These must be kept in sync with `mod.rs`. */
    private static final int ACTION_KIND_REPLY = 1;
    private static final int ACTION_FLAG_FOREGROUND = 1;
    private static final int ACTION_FLAG_AUTHENTICATION_REQUIRED = 1 << 1;
    /* Indexed by `mod.rs`'s semantic action codes, 0 being none. */
    private static final int[] SEMANTIC_ACTIONS = {
        Notification.Action.SEMANTIC_ACTION_NONE,
        Notification.Action.SEMANTIC_ACTION_MARK_AS_READ,
        Notification.Action.SEMANTIC_ACTION_DELETE,
        Notification.Action.SEMANTIC_ACTION_ARCHIVE,
        Notification.Action.SEMANTIC_ACTION_MUTE,
        Notification.Action.SEMANTIC_ACTION_UNMUTE,
    };
    /* What AndroidX writes on every action, which Android Auto reads. */
    private static final String EXTRA_SEMANTIC_ACTION = "android.support.action.semanticAction";
    private static final String EXTRA_SHOWS_USER_INTERFACE =
            "android.support.action.showsUserInterface";

    /*
     * The next post's number, from a random start so an earlier run's posts can't match. Only used
     * on the queue's thread.
     */
    private static long nextPostNumber = new Random().nextLong();

    private final boolean reportsDismissal;
    /* In ms, or -1. */
    private final long timeout;
    /* Rust's number for this showing of a progress notification, or 0 without progress. */
    private final long progressGeneration;
    private final String[] keys;
    private final String[] values;
    private final String[] actionIds;
    private final String[] actionTitles;
    private final String[] actionPlaceholders;
    private final int[] actionKinds;
    private final int[] actionFlags;
    private final int[] actionSemantics;

    Interactions(boolean reportsDismissal, long timeout, long progressGeneration, String[] keys,
            String[] values, String[] actionIds, String[] actionTitles,
            String[] actionPlaceholders, int[] actionKinds, int[] actionFlags,
            int[] actionSemantics) {
        this.reportsDismissal = reportsDismissal;
        this.timeout = timeout;
        this.progressGeneration = progressGeneration;
        this.keys = keys;
        this.values = values;
        this.actionIds = actionIds;
        this.actionTitles = actionTitles;
        this.actionPlaceholders = actionPlaceholders;
        this.actionKinds = actionKinds;
        this.actionFlags = actionFlags;
        this.actionSemantics = actionSemantics;
    }

    /* Puts them on notification `id`, along with its timeout, which its delete intent has to know. */
    void attach(Context context, Notification.Builder builder, String id, boolean isPersistent,
            boolean isGrouped) {
        long postNumber = nextPostNumber++;
        // A status update re-posts it with these intents, so it reads the number they carry here.
        builder.getExtras().putLong(InteractionIntents.EXTRA_POST_NUMBER, postNumber);
        builder.setContentIntent(InteractionIntents.contentIntent(
                context, id, !isPersistent, progressGeneration, postNumber, keys, values));
        long timeoutAt = -1;
        if (timeout > 0 && !isPersistent) {
            timeoutAt = SystemClock.elapsedRealtime() + timeout;
            builder.setTimeoutAfter(timeout);
            // A status update re-posts it, and reads this so the timeout still ends here.
            builder.getExtras().putLong(InteractionIntents.EXTRA_TIMEOUT_AT, timeoutAt);
        }
        // Only removals that get reported, time out, end a progress notification, or can empty a
        // group's summary reach us.
        if (reportsDismissal || timeoutAt >= 0 || progressGeneration != 0 || isGrouped) {
            builder.setDeleteIntent(InteractionIntents.deleteIntent(context, id, reportsDismissal,
                    timeoutAt, progressGeneration, postNumber, keys, values));
        }
        ArrayList<Notification.Action> actions = new ArrayList<Notification.Action>();
        for (int i = 0; i < actionIds.length; i++) {
            boolean isReply = actionKinds[i] == ACTION_KIND_REPLY;
            // A fallback-mode reply opens the app to deliver its text.
            boolean showsUserInterface = (actionFlags[i] & ACTION_FLAG_FOREGROUND) != 0
                    || (isReply && !InteractionIntents.isToolkitMode());
            PendingIntent pending = InteractionIntents.actionIntent(context, id, actionIds[i],
                    isReply, showsUserInterface, postNumber, keys, values);
            if (pending == null) {
                continue;
            }
            Notification.Action.Builder action =
                    new Notification.Action.Builder((Icon) null, actionTitles[i], pending);
            int semanticAction = isReply
                    ? Notification.Action.SEMANTIC_ACTION_REPLY
                    : SEMANTIC_ACTIONS[actionSemantics[i]];
            // As AndroidX writes them, so Android Auto treats these like NotificationCompat's.
            Bundle extras = new Bundle();
            extras.putInt(EXTRA_SEMANTIC_ACTION, semanticAction);
            extras.putBoolean(EXTRA_SHOWS_USER_INTERFACE, showsUserInterface);
            action.addExtras(extras);
            if (Build.VERSION.SDK_INT >= 28) {
                action.setSemanticAction(semanticAction);
            }
            if (Build.VERSION.SDK_INT >= 31
                    && (actionFlags[i] & ACTION_FLAG_AUTHENTICATION_REQUIRED) != 0) {
                action.setAuthenticationRequired(true);
            }
            if (isReply) {
                String label =
                        actionPlaceholders[i] != null ? actionPlaceholders[i] : actionTitles[i];
                action.addRemoteInput(new RemoteInput.Builder(InteractionIntents.REMOTE_INPUT_KEY)
                        .setLabel(label)
                        .build());
            }
            actions.add(action.build());
        }
        builder.setActions(actions.toArray(new Notification.Action[0]));
    }
}
