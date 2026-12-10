/* This file is compiled by build.rs. */

package robius.notifications;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.util.Log;

/*
 * The receiver registered while the app runs: swipes and timeouts, the scheduling alarm, and in
 * fallback mode the buttons. Below Android 13 any app can send to it, so it only acts on intents
 * that carry the secret.
 */
final class InteractionReceiver extends BroadcastReceiver {
    private static boolean isRegistered;

    static synchronized void register(Context context) {
        if (isRegistered) {
            return;
        }
        IntentFilter filter = new IntentFilter();
        filter.addAction(InteractionIntents.ACTION_INTERACTION);
        filter.addAction(InteractionIntents.ACTION_WAKE);
        // Our intents carry a data URI, so the filter has to match its scheme too.
        filter.addDataScheme(InteractionIntents.DATA_SCHEME);
        if (Build.VERSION.SDK_INT >= 33) {
            context.registerReceiver(
                    new InteractionReceiver(), filter, Context.RECEIVER_NOT_EXPORTED);
        } else {
            context.registerReceiver(new InteractionReceiver(), filter);
        }
        isRegistered = true;
    }

    @Override
    public void onReceive(Context context, Intent intent) {
        Hold hold = null;
        try {
            if (InteractionIntents.ACTION_WAKE.equals(intent.getAction())) {
                // The alarm's wake lock lasts as long as its broadcast, which waits for the posts.
                if (InteractionIntents.isOurs(intent)) {
                    hold = new Hold(goAsync(), SystemClock.uptimeMillis());
                    Notifications.rustScheduleWake(hold);
                }
                return;
            }
            // Conversation shortcuts start activities and carry no secret, so a broadcast
            // with one is forged.
            if (intent.hasExtra(InteractionIntents.EXTRA_CONVERSATION_ID)) {
                return;
            }
            int kind = intent.getIntExtra(InteractionIntents.EXTRA_KIND, -1);
            // A button's work gets the broadcast's time; a swipe has nothing to finish.
            if (kind == InteractionIntents.KIND_ACTION || kind == InteractionIntents.KIND_REPLY) {
                hold = new Hold(goAsync(), SystemClock.uptimeMillis());
            }
            Notifications.rustDeliverIntent(intent, hold);
        } catch (Throwable e) {
            Log.w(Notifications.TAG, "Couldn't take a notification interaction", e);
            if (hold != null) {
                hold.finish();
            }
        }
    }

    /*
     * Keeps a broadcast going while its work runs: a fallback-mode button's, or the alarm's due
     * posts. It finishes when that's done or 8 s after it came in, our own bound, not Android's.
     */
    static final class Hold {
        private static final long HOLD_LIMIT_MS = 8_000;
        private static final Handler MAIN = new Handler(Looper.getMainLooper());

        private PendingResult pending;
        /* A Rust callback for when time runs out first, or 0. */
        private long onExpiring;

        Hold(PendingResult pending, long receivedAt) {
            this.pending = pending;
            MAIN.postAtTime(this::expire, receivedAt + HOLD_LIMIT_MS);
        }

        /* Returns false, keeping nothing, if the hold already ended. */
        synchronized boolean setOnExpiring(long callback) {
            if (pending == null) {
                return false;
            }
            onExpiring = callback;
            return true;
        }

        /* Finishes the broadcast, returning the unused Rust callback (or 0) for Rust to free. */
        long finish() {
            PendingResult result;
            long callback;
            synchronized (this) {
                result = pending;
                callback = onExpiring;
                pending = null;
                onExpiring = 0;
            }
            if (result != null) {
                result.finish();
            }
            return callback;
        }

        private void expire() {
            long callback;
            synchronized (this) {
                if (pending == null) {
                    return;
                }
                callback = onExpiring;
                onExpiring = 0;
            }
            if (callback != 0) {
                Notifications.rustRunCallback(callback);
            }
            finish();
        }
    }
}
