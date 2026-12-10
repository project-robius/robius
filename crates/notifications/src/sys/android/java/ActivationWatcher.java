/* This file is compiled by build.rs. */

package robius.notifications;

import android.app.Activity;
import android.app.ActivityManager;
import android.app.Application;
import android.app.RemoteInput;
import android.content.Context;
import android.content.Intent;
import android.os.Build;
import android.os.Bundle;
import android.util.Log;

import java.io.File;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.security.MessageDigest;
import java.util.HashSet;
import java.util.WeakHashMap;

/*
 * Fallback mode's taps and quick replies, and conversation shortcuts, which arrive as the launcher
 * activity's intent. It only ever looks at an activity's intent on the UI thread.
 */
final class ActivationWatcher implements Application.ActivityLifecycleCallbacks {
    private static final String RECORD_FILE = "robius-notifications-activations";
    private static final int DIGEST_LENGTH = 32;
    private static final int ENTRY_LENGTH = Integer.BYTES + DIGEST_LENGTH;

    private static boolean isRegistered;
    private static volatile File recordFile;
    /*
     * The taps, replies and shortcuts that started activities in the app's live tasks, each as its
     * task id followed by a digest of the intent. Guarded by itself.
     */
    private static final HashSet<ByteBuffer> delivered = new HashSet<ByteBuffer>();
    /* The activities we've looked at in this process. UI thread only. */
    private static final WeakHashMap<Activity, Boolean> seen = new WeakHashMap<Activity, Boolean>();

    @SuppressWarnings("deprecation")
    static synchronized void register(Context context) {
        if (isRegistered || !(context instanceof Application)) {
            return;
        }
        recordFile = new File(context.getNoBackupFilesDir(), RECORD_FILE);
        byte[] saved;
        try {
            saved = Files.readAllBytes(recordFile.toPath());
        } catch (IOException e) {
            // Nothing was delivered yet, or it's unreadable, which at worst delivers one again.
            saved = new byte[0];
        }
        // Only a live task can bring an activity back, so the record keeps just theirs.
        HashSet<Integer> liveTasks = new HashSet<Integer>();
        for (ActivityManager.AppTask task :
                context.getSystemService(ActivityManager.class).getAppTasks()) {
            try {
                ActivityManager.RecentTaskInfo info = task.getTaskInfo();
                liveTasks.add(Build.VERSION.SDK_INT >= 29 ? info.taskId : info.persistentId);
            } catch (IllegalArgumentException e) {
                // It went away while we looked.
            }
        }
        ByteBuffer entries = ByteBuffer.wrap(saved);
        int kept = 0;
        synchronized (delivered) {
            while (entries.remaining() >= ENTRY_LENGTH) {
                ByteBuffer entry = ByteBuffer.wrap(new byte[ENTRY_LENGTH]);
                entries.get(entry.array());
                if (liveTasks.contains(entry.getInt(0)) && delivered.add(entry)) {
                    kept++;
                }
            }
        }
        if (kept * ENTRY_LENGTH != saved.length) {
            save();
        }
        ((Application) context).registerActivityLifecycleCallbacks(new ActivationWatcher());
        isRegistered = true;
    }

    /* For an activity created before the watcher was registered. */
    static void checkCurrent(final Activity activity) {
        activity.runOnUiThread(() -> deliver(activity, false));
    }

    /*
     * Hands the activity's intent over if a tap, reply or shortcut started it. A restored activity
     * or a launch from Recents carries an old intent, which only ever gets cleared.
     */
    private static void deliver(Activity activity, boolean isRestored) {
        try {
            boolean isFirstLook = seen.put(activity, Boolean.TRUE) == null;
            Intent intent = activity.getIntent();
            // The toolkit's router hands its own intents over.
            if (intent == null
                    || InteractionIntents.ACTION_INTERACTION.equals(intent.getAction())) {
                return;
            }
            String token = intent.getStringExtra(InteractionIntents.EXTRA_TOKEN);
            String conversationId =
                    intent.getStringExtra(InteractionIntents.EXTRA_CONVERSATION_ID);
            if (token == null && conversationId == null) {
                return;
            }
            Intent copy = new Intent(intent);
            // Gone from the activity's copy only, so its next resume won't deliver it again.
            intent.removeExtra(InteractionIntents.EXTRA_TOKEN);
            intent.removeExtra(InteractionIntents.EXTRA_CONVERSATION_ID);
            intent.removeExtra(InteractionIntents.EXTRA_SECRET);
            boolean isFromHistory =
                    (intent.getFlags() & Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) != 0;
            if (isRestored || isFromHistory) {
                return;
            }
            // An unseen restore hands our first look the intent that started the task, which never
            // has the flag Android puts on one bringing an existing task forward.
            boolean isBroughtToFront =
                    (intent.getFlags() & Intent.FLAG_ACTIVITY_BROUGHT_TO_FRONT) != 0;
            if (isFirstLook && !isBroughtToFront) {
                String delivery;
                if (token != null) {
                    // A reply's PendingIntent keeps its token, so the text tells replies apart.
                    Bundle results = RemoteInput.getResultsFromIntent(copy);
                    CharSequence reply = results != null
                            ? results.getCharSequence(InteractionIntents.REMOTE_INPUT_KEY)
                            : null;
                    delivery = "tap\u0000" + token + "\u0000" + (reply != null ? reply : "");
                } else {
                    delivery = "shortcut\u0000" + conversationId;
                }
                byte[] digest = MessageDigest.getInstance("SHA-256")
                        .digest(delivery.getBytes(StandardCharsets.UTF_8));
                byte[] entry = ByteBuffer.allocate(ENTRY_LENGTH)
                        .putInt(activity.getTaskId())
                        .put(digest)
                        .array();
                synchronized (delivered) {
                    if (!delivered.add(ByteBuffer.wrap(entry))) {
                        return;
                    }
                }
                PostQueue.runInBackground(ActivationWatcher::save);
            }
            Notifications.rustDeliverIntent(copy, null);
        } catch (Throwable e) {
            Log.w(Notifications.TAG, "Couldn't take a notification tap", e);
        }
    }

    private static void save() {
        ByteBuffer bytes;
        synchronized (delivered) {
            bytes = ByteBuffer.allocate(delivered.size() * ENTRY_LENGTH);
            for (ByteBuffer entry : delivered) {
                bytes.put(entry.array());
            }
        }
        try {
            InteractionIntents.replaceFile(recordFile, bytes.array());
        } catch (IOException e) {
            Log.w(Notifications.TAG, "Couldn't save which notification taps were delivered", e);
        }
    }

    @Override
    public void onActivityCreated(Activity activity, Bundle savedInstanceState) {
        deliver(activity, savedInstanceState != null);
    }

    /* A tap on a running activity comes through `onNewIntent`, which hosts pass to `setIntent`. */
    @Override
    public void onActivityResumed(Activity activity) {
        deliver(activity, false);
    }

    @Override public void onActivityStarted(Activity activity) {}
    @Override public void onActivityPaused(Activity activity) {}
    @Override public void onActivityStopped(Activity activity) {}
    @Override public void onActivitySaveInstanceState(Activity activity, Bundle outState) {}
    @Override public void onActivityDestroyed(Activity activity) {}
}
