/* This file is compiled by build.rs. */

package robius.notifications;

import android.app.PendingIntent;
import android.app.RemoteInput;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ComponentInfo;
import android.content.pm.PackageManager;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.SystemClock;
import android.util.Log;

import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.security.MessageDigest;
import java.security.SecureRandom;
import java.util.Arrays;
import java.util.UUID;

/*
 * What a notification's intents carry, where they go, and the per-install secret that tells ours
 * from forged ones. Other apps can't read a PendingIntent's extras, nor `fillIn` replace them.
 */
final class InteractionIntents {
    static final String ACTION_INTERACTION = "robius.notifications.INTERACTION";
    static final String ACTION_WAKE = "robius.notifications.WAKE";
    static final String DATA_SCHEME = "robius-notification";

    /* These kinds must be kept in sync with the `KIND_*` constants in `intent.rs`. */
    static final int KIND_ACTIVATED = 0;
    static final int KIND_DISMISSED = 1;
    static final int KIND_ACTION = 2;
    static final int KIND_REPLY = 3;
    static final int KIND_OPEN_CONVERSATION = 4;
    /* A progress notification went away without anything to report. */
    static final int KIND_CLOSED = 5;

    static final String EXTRA_ID = "robius.notifications.extra.ID";
    static final String EXTRA_KIND = "robius.notifications.extra.KIND";
    static final String EXTRA_ACTION_ID = "robius.notifications.extra.ACTION_ID";
    static final String EXTRA_METADATA_KEYS = "robius.notifications.extra.METADATA_KEYS";
    static final String EXTRA_METADATA_VALUES = "robius.notifications.extra.METADATA_VALUES";
    static final String EXTRA_SECRET = "robius.notifications.extra.SECRET";
    static final String EXTRA_TOKEN = "robius.notifications.extra.TOKEN";
    static final String EXTRA_AUTO_CANCEL = "robius.notifications.extra.AUTO_CANCEL";
    static final String EXTRA_REPORTS_DISMISSAL = "robius.notifications.extra.REPORTS_DISMISSAL";
    static final String EXTRA_TIMEOUT_AT = "robius.notifications.extra.TIMEOUT_AT";
    static final String EXTRA_CONVERSATION_ID = "robius.notifications.extra.CONVERSATION_ID";
    /* On the intents whose arrival means a progress notification went away. */
    static final String EXTRA_PROGRESS_GENERATION =
            "robius.notifications.extra.PROGRESS_GENERATION";
    /* Which post a notification's tap and delete intents came with, also kept in its extras. */
    static final String EXTRA_POST_NUMBER = "robius.notifications.extra.POST_NUMBER";
    static final String REMOTE_INPUT_KEY = "robius.notifications.REPLY";

    private static final String SECRET_FILE = "robius-notifications-secret";
    private static final int SECRET_LENGTH = 32;
    /* Hands a running launcher activity the intent, instead of only bringing it forward. */
    private static final int LAUNCH_FLAGS = Intent.FLAG_ACTIVITY_NEW_TASK
            | Intent.FLAG_ACTIVITY_SINGLE_TOP
            | Intent.FLAG_ACTIVITY_CLEAR_TOP;
    private static final int WAKE_REQUEST_CODE = 0;
    private static final int COMPONENT_RECEIVER = 0;
    private static final int COMPONENT_ACTIVITY = 1;
    private static final int COMPONENT_SERVICE = 2;

    private static volatile byte[] secret;
    /* The toolkit's components that the manifest declares unexported, or null. */
    private static volatile String receiverClass;
    private static volatile String activityClass;
    private static volatile String jobServiceClass;
    private static boolean areComponentsChecked;

    private InteractionIntents() {}

    /* What `parse` found in one of our intents. */
    static final class Parsed {
        final String id;
        final int kind;
        /* The action id of a button or reply, or the conversation id of a shortcut. */
        final String detail;
        final String reply;
        final String[] keys;
        final String[] values;
        /* The progress notification this intent's arrival removed, or 0. */
        final long progressGeneration;

        Parsed(String id, int kind, String detail, String reply, String[] keys, String[] values,
                long progressGeneration) {
            this.id = id;
            this.kind = kind;
            this.detail = detail;
            this.reply = reply;
            this.keys = keys;
            this.values = values;
            this.progressGeneration = progressGeneration;
        }
    }

    /* Keeps each toolkit component only if the manifest declares it, and not exported. */
    static synchronized void setToolkitComponents(
            Context context, String receiver, String activity, String jobService) {
        if (areComponentsChecked) {
            return;
        }
        PackageManager packages = context.getPackageManager();
        receiverClass = declared(context, packages, receiver, COMPONENT_RECEIVER,
                "buttons and replies only reach the app while it runs");
        activityClass = declared(context, packages, activity, COMPONENT_ACTIVITY,
                "taps open the launcher activity instead");
        jobServiceClass = declared(context, packages, jobService, COMPONENT_SERVICE,
                "unfinished work waits for the app's next start");
        areComponentsChecked = true;
    }

    private static String declared(
            Context context, PackageManager packages, String className, int type,
            String consequence) {
        if (className == null) {
            return null;
        }
        ComponentName component = new ComponentName(context, className);
        ComponentInfo info;
        try {
            switch (type) {
                case COMPONENT_RECEIVER:
                    info = packages.getReceiverInfo(component, 0);
                    break;
                case COMPONENT_ACTIVITY:
                    info = packages.getActivityInfo(component, 0);
                    break;
                default:
                    info = packages.getServiceInfo(component, 0);
                    break;
            }
        } catch (PackageManager.NameNotFoundException e) {
            Log.w(Notifications.TAG, "The app's manifest doesn't declare " + className
                    + ", so " + consequence);
            return null;
        }
        if (info.exported) {
            Log.w(Notifications.TAG, className + " is exported, so " + consequence);
            return null;
        }
        return className;
    }

    /* Whether buttons, replies and taps go to the toolkit's components rather than the launcher. */
    static boolean isToolkitMode() {
        return receiverClass != null && activityClass != null;
    }

    static String jobService() {
        return jobServiceClass;
    }

    /* Reads the secret, making one the first time. */
    static synchronized void loadSecret(Context context) {
        if (secret != null) {
            return;
        }
        File file = secretFile(context);
        // One byte more than a secret, so a file that's too long doesn't pass for one.
        byte[] bytes = new byte[SECRET_LENGTH + 1];
        int length = 0;
        try (FileInputStream input = new FileInputStream(file)) {
            int count;
            while (length < bytes.length
                    && (count = input.read(bytes, length, bytes.length - length)) > 0) {
                length += count;
            }
        } catch (IOException e) {
            length = 0;
        }
        secret = length == SECRET_LENGTH
                ? Arrays.copyOf(bytes, SECRET_LENGTH)
                : write(file, newSecret());
    }

    /* A new secret, so intents of notifications cancelled before it can't do anything any more. */
    static synchronized void rotateSecret(Context context) {
        secret = write(secretFile(context), newSecret());
    }

    private static File secretFile(Context context) {
        return new File(context.getNoBackupFilesDir(), SECRET_FILE);
    }

    private static byte[] newSecret() {
        byte[] bytes = new byte[SECRET_LENGTH];
        new SecureRandom().nextBytes(bytes);
        return bytes;
    }

    private static byte[] write(File file, byte[] bytes) {
        try {
            replaceFile(file, bytes);
        } catch (IOException e) {
            // This run still works; only intents of notifications it leaves behind stop working.
            Log.w(Notifications.TAG, "Couldn't save the notification secret", e);
        }
        return bytes;
    }

    /* Saves it through a temporary file, so a crash can't leave it half written. */
    static void replaceFile(File file, byte[] bytes) throws IOException {
        File temporary = new File(file.getPath() + ".tmp");
        try (FileOutputStream output = new FileOutputStream(temporary)) {
            output.write(bytes);
            output.getFD().sync();
        }
        if (!temporary.renameTo(file)) {
            throw new IOException("couldn't rename " + temporary);
        }
    }

    /* Whether the intent carries this install's secret. */
    static boolean isOurs(Intent intent) {
        byte[] expected = secret;
        byte[] given = intent.getByteArrayExtra(EXTRA_SECRET);
        return expected != null && given != null && MessageDigest.isEqual(expected, given);
    }

    /* The tap on a notification's body, which also ends a progress notification it removes. */
    static PendingIntent contentIntent(
            Context context, String id, boolean autoCancel, long progressGeneration,
            long postNumber, String[] keys, String[] values) {
        int flags = PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE;
        long closedGeneration = autoCancel ? progressGeneration : 0;
        // One intent per post, so a tap on an older one can't carry a newer one's number.
        String discriminator = "activated:" + postNumber;
        if (isToolkitMode()) {
            Intent route = interactionIntent(id, KIND_ACTIVATED, null, keys, values, discriminator)
                    .putExtra(EXTRA_AUTO_CANCEL, autoCancel)
                    .putExtra(EXTRA_PROGRESS_GENERATION, closedGeneration)
                    .putExtra(EXTRA_POST_NUMBER, postNumber);
            return PendingIntent.getActivities(context, requestCode(id, "activated"),
                    buildRoutedIntents(context, route), flags);
        }
        Intent launch = launchIntent(context);
        if (launch == null) {
            return null;
        }
        putFallbackTap(launch, id, KIND_ACTIVATED, null, keys, values, discriminator);
        launch.putExtra(EXTRA_AUTO_CANCEL, autoCancel)
                .putExtra(EXTRA_PROGRESS_GENERATION, closedGeneration)
                .putExtra(EXTRA_POST_NUMBER, postNumber);
        return PendingIntent.getActivity(context, requestCode(id, "activated"), launch, flags);
    }

    /* The tap on a group's summary, which opens the app the way its launcher icon does, or null. */
    static PendingIntent openIntent(Context context) {
        Intent launch = launchIntent(context);
        return launch == null ? null : PendingIntent.getActivity(
                context,
                requestCode("", "opened"),
                launch,
                PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);
    }

    /*
     * A button or quick reply; null when the app has nowhere to receive it. One that shows the
     * app's UI starts an activity, since Android 12+ won't let a receiver bring the app forward.
     * Each post gets its own PendingIntent through the request code, barring a hash collision, so
     * an older post's button or reply keeps its metadata. The data URI is the same in every post,
     * so SystemUI keeps a reply being typed open on the update's matching action.
     */
    static PendingIntent actionIntent(
            Context context, String id, String actionId, boolean isReply,
            boolean showsUserInterface, long postNumber, String[] keys, String[] values) {
        String discriminator = "action:" + actionId;
        int code = requestCode(id, discriminator + "\u0000" + postNumber);
        int kind = isReply ? KIND_REPLY : KIND_ACTION;
        // RemoteInput fills in the reply, so it needs a mutable PendingIntent (default before 12).
        int mutability = !isReply
                ? PendingIntent.FLAG_IMMUTABLE
                : Build.VERSION.SDK_INT >= 31 ? PendingIntent.FLAG_MUTABLE : 0;
        int flags = PendingIntent.FLAG_UPDATE_CURRENT | mutability;
        if (isToolkitMode()) {
            Intent intent = interactionIntent(id, kind, actionId, keys, values, discriminator);
            if (showsUserInterface) {
                // RemoteInput fills in the last intent, which is the route.
                return PendingIntent.getActivities(context, code,
                        buildRoutedIntents(context, intent), flags);
            }
            // A manifest receiver, so Android starts the app's process for it if it has to.
            intent.setComponent(new ComponentName(context, receiverClass))
                    .addFlags(Intent.FLAG_RECEIVER_FOREGROUND);
            return PendingIntent.getBroadcast(context, code, intent, flags);
        }
        if (showsUserInterface) {
            // The launcher activity, which also keeps a reply typed after the process died from
            // getting lost.
            Intent launch = launchIntent(context);
            if (launch == null) {
                return null;
            }
            putFallbackTap(launch, id, kind, actionId, keys, values, discriminator);
            return PendingIntent.getActivity(context, code, launch, flags);
        }
        Intent intent = interactionIntent(id, kind, actionId, keys, values, discriminator)
                .setPackage(context.getPackageName())
                .addFlags(Intent.FLAG_RECEIVER_FOREGROUND);
        return PendingIntent.getBroadcast(context, code, intent, flags);
    }

    /*
     * Sent when the notification goes without a tap, to our runtime receiver only, so a swipe
     * never starts a process. `timeoutAt` tells a timeout from a swipe.
     */
    static PendingIntent deleteIntent(
            Context context, String id, boolean reportsDismissal, long timeoutAt,
            long progressGeneration, long postNumber, String[] keys, String[] values) {
        // One intent per post, as for the tap.
        String discriminator = "dismissed:" + postNumber;
        Intent intent = interactionIntent(id, KIND_DISMISSED, null, keys, values, discriminator)
                .setPackage(context.getPackageName())
                .addFlags(Intent.FLAG_RECEIVER_FOREGROUND)
                .putExtra(EXTRA_REPORTS_DISMISSAL, reportsDismissal)
                .putExtra(EXTRA_TIMEOUT_AT, timeoutAt)
                .putExtra(EXTRA_PROGRESS_GENERATION, progressGeneration)
                .putExtra(EXTRA_POST_NUMBER, postNumber);
        return PendingIntent.getBroadcast(
                context,
                requestCode(id, "dismissed"),
                intent,
                PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);
    }

    /*
     * What a conversation's launcher shortcut starts. There's no secret, since a pinned shortcut
     * outlives every rotation, so it can only ask to open the conversation.
     */
    static Intent[] shortcutIntents(Context context, String conversationId) {
        if (isToolkitMode()) {
            return buildRoutedIntents(context,
                    new Intent(ACTION_INTERACTION).putExtra(EXTRA_CONVERSATION_ID, conversationId));
        }
        Intent launch = launchIntent(context);
        if (launch == null) {
            return null;
        }
        launch.setFlags(LAUNCH_FLAGS);
        launch.putExtra(EXTRA_CONVERSATION_ID, conversationId);
        return new Intent[] { launch };
    }

    /* The alarm that shows scheduled notifications on time. */
    static PendingIntent wakeIntent(Context context) {
        Intent intent = new Intent(ACTION_WAKE)
                .setPackage(context.getPackageName())
                .setData(Uri.parse(DATA_SCHEME + "://wake"))
                // Android 14+ would otherwise hold it back from a cached process.
                .addFlags(Intent.FLAG_RECEIVER_FOREGROUND)
                .putExtra(EXTRA_SECRET, secret);
        return PendingIntent.getBroadcast(
                context,
                WAKE_REQUEST_CODE,
                intent,
                PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);
    }

    /*
     * Reads one of our intents. Anything without this install's secret is dropped before it can
     * have any effect, except a conversation shortcut, which only asks to open the conversation.
     */
    static Parsed parse(Intent intent) {
        if (intent == null) {
            return null;
        }
        String[] none = new String[0];
        String conversationId = intent.getStringExtra(EXTRA_CONVERSATION_ID);
        if (conversationId != null) {
            return new Parsed("", KIND_OPEN_CONVERSATION, conversationId, null, none, none, 0);
        }
        Uri data = intent.getData();
        if (data == null || !DATA_SCHEME.equals(data.getScheme()) || !isOurs(intent)) {
            return null;
        }
        String id = intent.getStringExtra(EXTRA_ID);
        if (id == null) {
            return null;
        }
        String[] keys = intent.getStringArrayExtra(EXTRA_METADATA_KEYS);
        String[] values = intent.getStringArrayExtra(EXTRA_METADATA_VALUES);
        if (keys == null || values == null || keys.length != values.length) {
            keys = none;
            values = none;
        }
        long progressGeneration = intent.getLongExtra(EXTRA_PROGRESS_GENERATION, 0);
        long postNumber = intent.getLongExtra(EXTRA_POST_NUMBER, 0);
        int kind = intent.getIntExtra(EXTRA_KIND, -1);
        switch (kind) {
            case KIND_ACTIVATED: {
                // A tap on an older post leaves the newer one, and its progress, in place.
                boolean isRemoval = intent.getBooleanExtra(EXTRA_AUTO_CANCEL, false)
                        && PostQueue.handleRemoval(id, postNumber);
                return new Parsed(id, KIND_ACTIVATED, null, null, keys, values,
                        isRemoval ? progressGeneration : 0);
            }
            case KIND_DISMISSED: {
                // A dismissal of an older post isn't news, since the newer one still shows.
                if (!PostQueue.handleRemoval(id, postNumber)) {
                    return null;
                }
                long timeoutAt = intent.getLongExtra(EXTRA_TIMEOUT_AT, -1);
                boolean hasTimedOut = timeoutAt >= 0 && SystemClock.elapsedRealtime() >= timeoutAt;
                boolean isReported =
                        intent.getBooleanExtra(EXTRA_REPORTS_DISMISSAL, false) && !hasTimedOut;
                if (!isReported && progressGeneration == 0) {
                    return null;
                }
                return new Parsed(id, isReported ? KIND_DISMISSED : KIND_CLOSED, null, null, keys,
                        values, progressGeneration);
            }
            case KIND_ACTION:
            case KIND_REPLY: {
                String actionId = intent.getStringExtra(EXTRA_ACTION_ID);
                if (actionId == null) {
                    return null;
                }
                if (kind == KIND_ACTION) {
                    return new Parsed(id, KIND_ACTION, actionId, null, keys, values, 0);
                }
                Bundle results = RemoteInput.getResultsFromIntent(intent);
                CharSequence text =
                        results != null ? results.getCharSequence(REMOTE_INPUT_KEY) : null;
                // A reply that came without text can still open the conversation.
                if (text == null) {
                    return new Parsed(id, KIND_ACTIVATED, null, null, keys, values, 0);
                }
                return new Parsed(id, KIND_REPLY, actionId, text.toString(), keys, values, 0);
            }
            default:
                return null;
        }
    }

    private static Intent launchIntent(Context context) {
        return context.getPackageManager().getLaunchIntentForPackage(context.getPackageName());
    }

    /*
     * Toolkit mode's launcher activity with the router on top. The router hands `route` over and
     * finishes, revealing the app's plain launch intent, so Recents can never replay it.
     */
    private static Intent[] buildRoutedIntents(Context context, Intent route) {
        route.setComponent(new ComponentName(context, activityClass));
        Intent launch = launchIntent(context);
        if (launch == null) {
            return new Intent[] { route.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK) };
        }
        return new Intent[] { launch.setFlags(LAUNCH_FLAGS), route };
    }

    private static Intent interactionIntent(
            String id, int kind, String actionId, String[] keys, String[] values,
            String discriminator) {
        Intent intent = new Intent(ACTION_INTERACTION).setData(dataUri(id, discriminator));
        putInteraction(intent, id, kind, actionId, keys, values);
        return intent;
    }

    /* The launcher activity's intent in fallback mode, which ActivationWatcher picks up. */
    private static void putFallbackTap(
            Intent launch, String id, int kind, String actionId, String[] keys, String[] values,
            String discriminator) {
        launch.setFlags(LAUNCH_FLAGS);
        launch.setData(dataUri(id, discriminator));
        putInteraction(launch, id, kind, actionId, keys, values);
        launch.putExtra(EXTRA_TOKEN, UUID.randomUUID().toString());
    }

    private static void putInteraction(
            Intent intent, String id, int kind, String actionId, String[] keys, String[] values) {
        intent.putExtra(EXTRA_ID, id)
                .putExtra(EXTRA_KIND, kind)
                .putExtra(EXTRA_METADATA_KEYS, keys)
                .putExtra(EXTRA_METADATA_VALUES, values)
                .putExtra(EXTRA_SECRET, secret);
        if (actionId != null) {
            intent.putExtra(EXTRA_ACTION_ID, actionId);
        }
    }

    /* Unique per (id, discriminator), so two buttons' intents never stand in for each other. */
    private static Uri dataUri(String id, String discriminator) {
        return Uri.parse(DATA_SCHEME + "://" + Uri.encode(id) + "/" + Uri.encode(discriminator));
    }

    private static int requestCode(String id, String discriminator) {
        return (id + "\u0000" + discriminator).hashCode();
    }
}
