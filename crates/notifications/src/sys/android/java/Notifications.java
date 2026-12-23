/* This file is compiled by build.rs. */

package robius.notifications;

import android.app.Activity;
import android.app.AlarmManager;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationChannelGroup;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Person;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.LocusId;
import android.content.res.Resources;
import android.graphics.Bitmap;
import android.os.Build;
import android.provider.Settings;
import android.util.DisplayMetrics;

import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;

/*
 * Everything Rust calls. Failures reach Rust as exceptions, which it logs with their stack traces.
 */
public final class Notifications {
    static final String TAG = "robius.notifications";

    /* These must be kept in sync with `mod.rs`. */
    private static final int FLAG_SILENT = 1;
    private static final int FLAG_BYPASS_DND = 1 << 1;
    private static final int FLAG_ALERTS_ONCE = 1 << 2;
    private static final int FLAG_REPLACES_ONLY = 1 << 3;
    private static final int FLAG_REPORTS_DISMISSAL = 1 << 4;
    private static final int FLAG_PERSISTENT = 1 << 5;
    private static final int FLAG_GROUP_CONVERSATION = 1 << 6;
    private static final int FLAG_NO_SUGGESTED_ACTIONS = 1 << 7;

    /* Channels for notifications without one, by urgency, since importance sticks to a channel. */
    private static final String[] DEFAULT_CHANNEL_IDS = {
        "robius.notifications.default.quiet",
        "robius.notifications.default",
        "robius.notifications.default.high",
        "robius.notifications.default.urgent",
    };
    private static final String[] DEFAULT_CHANNEL_NAMES = {
        "Quiet notifications",
        "Notifications",
        "Important notifications",
        "Urgent notifications",
    };
    private static final int[] IMPORTANCES = {
        NotificationManager.IMPORTANCE_LOW,
        NotificationManager.IMPORTANCE_DEFAULT,
        NotificationManager.IMPORTANCE_HIGH,
        NotificationManager.IMPORTANCE_HIGH,
    };
    /*
     * Android lets whole channels through Do Not Disturb, so notifications without a channel that
     * ask for it get default channels of their own.
     */
    private static final String BYPASS_DND_CHANNEL_ID_SUFFIX = ".bypass_dnd";
    private static final String BYPASS_DND_CHANNEL_NAME_SUFFIX = " that override Do Not Disturb";
    /* Who MessagingStyle shows the user's own messages from. */
    private static final String USER_NAME = "You";

    /*
     * What this process gave each channel, so an unchanged one costs no binder calls. One asking
     * to bypass Do Not Disturb asks once more after the app's access to it changes.
     */
    private static final HashMap<String, String> channels = new HashMap<String, String>();
    /*
     * The channels this process asked to bypass Do Not Disturb since the app's access to it last
     * changed. Guarded by `channels`.
     */
    private static final HashSet<String> bypassingChannels = new HashSet<String>();
    /* How often that access changed. Guarded by `channels`. */
    private static long policyAccessChanges;
    private static boolean isInitialized;

    /*
     * These must be kept in sync with the natives `class.rs` registers.
     */
    static native void rustPermissionCallback(long callback, boolean isGranted);
    /* `error` is null when the show went fine. */
    static native void rustShowCallback(long callback, String error);
    static native void rustScheduleWake(Object hold);
    static native void rustRunCallback(long callback);
    static native void rustDeliverIntent(Intent intent, Object hold);

    private Notifications() {}

    /* Which toolkit components the manifest has, the secret, the queue and our receivers. */
    public static synchronized void init(
            Context context, String receiver, String activity, String jobService) {
        if (isInitialized) {
            return;
        }
        Context app = context.getApplicationContext();
        if (app == null) {
            app = context;
        }
        InteractionIntents.setToolkitComponents(app, receiver, activity, jobService);
        InteractionIntents.loadSecret(app);
        PostQueue.start(app);
        InteractionReceiver.register(app);
        ActivationWatcher.register(app);
        watchPolicyAccess(app);
        isInitialized = true;
    }

    /*
     * Android only takes a channel's request to bypass Do Not Disturb while the app has access
     * to it, which the user can grant while the app runs. Each such channel then asks again.
     */
    private static void watchPolicyAccess(Context context) {
        BroadcastReceiver receiver = new BroadcastReceiver() {
            @Override
            public void onReceive(Context context, Intent intent) {
                synchronized (channels) {
                    policyAccessChanges++;
                    bypassingChannels.clear();
                }
            }
        };
        // It carries no data URI, so InteractionReceiver's filter can't take it.
        IntentFilter filter = new IntentFilter(
                NotificationManager.ACTION_NOTIFICATION_POLICY_ACCESS_GRANTED_CHANGED);
        if (Build.VERSION.SDK_INT >= 33) {
            context.registerReceiver(receiver, filter, Context.RECEIVER_NOT_EXPORTED);
        } else {
            context.registerReceiver(receiver, filter);
        }
    }

    public static void setStatusIcon(byte[] png) {
        Images.setStatusIcon(png);
    }

    public static boolean areNotificationsEnabled(Context context) {
        return context.getSystemService(NotificationManager.class).areNotificationsEnabled();
    }

    /* Builds a notification for the post queue. Unset strings are null, unset arrays empty. */
    public static Post prepare(
            Context context,
            String id,
            String title,
            String body,
            String subtitle,
            String[] channel,         // {id, name, description, group id, group name}, or null
            int urgency,              // picks the importance: 0 low, 1 normal, 2 high, 3 critical
            int flags,
            String group,
            String imagePath,
            String[] conversation,    // {id, name, icon path}, or null
            String[] senderIds,       // the messages, oldest first
            String[] senderNames,
            String[] senderIcons,
            String[] texts,
            long[] timestamps,        // ms since the epoch
            String[] messageImages,   // image paths, or nulls
            int progressCurrent,
            int progressTotal,        // -1 without progress, 0 when indeterminate
            long progressGeneration,  // Rust's number for this showing, or 0 without progress
            long when,                // ms since the epoch, or -1
            long timeout,             // ms, or -1
            int visibility,           // -2 unset, 0 public, 1 private, 2 secret
            String[] metadataKeys,
            String[] metadataValues,
            String[] actionIds,
            String[] actionTitles,
            String[] actionPlaceholders,
            int[] actionKinds,
            int[] actionFlags,
            int[] actionSemantics) {
        NotificationManager manager = context.getSystemService(NotificationManager.class);
        boolean isPersistent = (flags & FLAG_PERSISTENT) != 0;
        String channelId = ensureChannel(manager, channel, urgency, (flags & FLAG_BYPASS_DND) != 0);

        Notification.Builder builder = new Notification.Builder(context, channelId)
                .setAutoCancel(!isPersistent)
                .setOngoing(isPersistent);
        Images.setSmallIcon(context, builder);
        if (title != null) {
            builder.setContentTitle(title);
        }
        if (body != null) {
            builder.setContentText(body);
        }
        if (subtitle != null) {
            builder.setSubText(subtitle);
        }
        if (when >= 0) {
            builder.setWhen(when).setShowWhen(true);
        }
        if (progressTotal >= 0) {
            builder.setProgress(progressTotal, progressCurrent, progressTotal == 0);
        }
        if (Build.VERSION.SDK_INT >= 29 && (flags & FLAG_NO_SUGGESTED_ACTIONS) != 0) {
            builder.setAllowSystemGeneratedContextualActions(false);
        }
        switch (visibility) {
            case 0: builder.setVisibility(Notification.VISIBILITY_PUBLIC); break;
            case 1: builder.setVisibility(Notification.VISIBILITY_PRIVATE); break;
            case 2: builder.setVisibility(Notification.VISIBILITY_SECRET); break;
            default: break;
        }
        if (conversation != null) {
            // Do Not Disturb's message exceptions go by this on Android 8.x.
            builder.setCategory(Notification.CATEGORY_MESSAGE);
            if (Build.VERSION.SDK_INT >= 30) {
                builder.setShortcutId(conversation[0]);
                builder.setLocusId(new LocusId(conversation[0]));
            }
        }
        if (conversation != null && texts.length > 0) {
            setMessagingStyle(context, builder, conversation[1],
                    (flags & FLAG_GROUP_CONVERSATION) != 0, conversation[2], imagePath,
                    senderIds, senderNames, senderIcons, texts, timestamps, messageImages);
        } else {
            // Android 8.1 and up shrink a big picture to fit within about the screen's short side
            // both ways, so its longer side counts.
            DisplayMetrics display = Resources.getSystem().getDisplayMetrics();
            Bitmap picture = Images.decode(
                    imagePath, Math.min(display.widthPixels, display.heightPixels));
            if (picture != null) {
                builder.setStyle(new Notification.BigPictureStyle().bigPicture(picture));
            } else if (body != null) {
                builder.setStyle(new Notification.BigTextStyle().bigText(body));
            }
        }

        Interactions interactions = new Interactions((flags & FLAG_REPORTS_DISMISSAL) != 0,
                timeout, progressGeneration, metadataKeys, metadataValues, actionIds, actionTitles,
                actionPlaceholders, actionKinds, actionFlags, actionSemantics);

        // A stack with a persistent notification in it can't be swiped away, or takes that along,
        // and a stack hides progress bars. If the last ones in it time out while the app isn't
        // running, its summary stays behind, unless that can time out too.
        boolean isAlone = isPersistent || progressTotal >= 0
                || (timeout > 0 && !PostQueue.CAN_SUMMARY_TIME_OUT);
        String stack = group != null || isAlone ? group : Post.DEFAULT_GROUP;
        return new Post(id, Post.NOTIFICATION_ID, builder, interactions, conversation, stack,
                isPersistent, channelId, (flags & FLAG_SILENT) != 0,
                (flags & FLAG_ALERTS_ONCE) != 0, (flags & FLAG_REPLACES_ONLY) != 0);
    }

    /* Rust's `callback`, unless it's 0, hears how the show went once the post is out. */
    public static void post(Post post, long callback) {
        PostQueue.post(post, callback);
    }

    public static void cancel(String id) {
        PostQueue.cancel(id);
    }

    public static void cancelAll(Context context) {
        // Taps and buttons of what's cancelled now can't do anything later.
        InteractionIntents.rotateSecret(context);
        PostQueue.cancelAll();
    }

    /* A null id removes every conversation. */
    public static void removeConversation(String conversationId) {
        PostQueue.removeConversation(conversationId);
    }

    public static void updateAfterReply(String id, String reply, String status, Post notice) {
        PostQueue.updateAfterReply(id, reply, status, notice);
    }

    /* `id` is the notification the interaction came from, or null. */
    public static void postUnfinished(String id, String status, Post notice) {
        PostQueue.postUnfinished(id, status, notice);
    }

    public static void runAfterQueued(long callback) {
        PostQueue.runAfterQueued(callback);
    }

    public static String[] getActiveNotificationIds() {
        return PostQueue.getActiveNotificationIds();
    }

    /*
     * The user's settings for the app, a channel, or a conversation in it, as {enabled, urgency,
     * sound, badge, customized, priority} with -1 for unknown. Kept in sync with `mod.rs`.
     */
    public static int[] getNotificationSettings(
            Context context, String channelId, String conversationId) {
        NotificationManager manager = context.getSystemService(NotificationManager.class);
        boolean isAppEnabled = manager.areNotificationsEnabled();
        int[] settings = new int[] { isAppEnabled ? 1 : 0, -1, -1, -1, -1, -1 };
        if (channelId == null) {
            return settings;
        }
        // Conversations have channels of their own from Android 11 on; the lookup falls back to
        // the parent channel.
        boolean isConversationScope = conversationId != null && Build.VERSION.SDK_INT >= 30;
        NotificationChannel channel = isConversationScope
                ? manager.getNotificationChannel(channelId, conversationId)
                : manager.getNotificationChannel(channelId);
        if (channel == null) {
            return settings;
        }
        // A blocked channel group silences its channels without touching their importance.
        boolean isGroupBlocked = false;
        if (Build.VERSION.SDK_INT >= 28 && channel.getGroup() != null) {
            NotificationChannelGroup group =
                    manager.getNotificationChannelGroup(channel.getGroup());
            isGroupBlocked = group != null && group.isBlocked();
        }
        int importance = channel.getImportance();
        settings[0] = isAppEnabled && !isGroupBlocked
                && importance != NotificationManager.IMPORTANCE_NONE ? 1 : 0;
        // 0 low, 1 normal, 2 high, as in `mod.rs`, staying -1 for none.
        if (importance != NotificationManager.IMPORTANCE_NONE
                && importance != NotificationManager.IMPORTANCE_UNSPECIFIED) {
            settings[1] = importance <= NotificationManager.IMPORTANCE_LOW ? 0
                    : importance == NotificationManager.IMPORTANCE_DEFAULT ? 1 : 2;
        }
        // The "Silent" setting lowers importance but leaves the sound set.
        settings[2] = importance >= NotificationManager.IMPORTANCE_DEFAULT
                && channel.getSound() != null ? 1 : 0;
        settings[3] = channel.canShowBadge() ? 1 : 0;
        if (Build.VERSION.SDK_INT >= 29) {
            boolean isCustomized = channel.hasUserSetImportance()
                    || (Build.VERSION.SDK_INT >= 30 && channel.hasUserSetSound());
            settings[4] = isCustomized ? 1 : 0;
        }
        if (isConversationScope) {
            settings[5] = channel.isImportantConversation() ? 1 : 0;
        }
        return settings;
    }

    public static void openSettings(Context context, String channelId, String conversationId) {
        NotificationManager manager = context.getSystemService(NotificationManager.class);
        Intent intent;
        // Settings closes at once on a channel that doesn't exist yet, so the app's page does.
        if (channelId == null || manager.getNotificationChannel(channelId) == null) {
            intent = new Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS);
        } else {
            intent = new Intent(Settings.ACTION_CHANNEL_NOTIFICATION_SETTINGS)
                    .putExtra(Settings.EXTRA_CHANNEL_ID, channelId);
            if (conversationId != null && Build.VERSION.SDK_INT >= 30) {
                intent.putExtra(Settings.EXTRA_CONVERSATION_ID, conversationId);
            }
        }
        intent.putExtra(Settings.EXTRA_APP_PACKAGE, context.getPackageName());
        // Settings needs its own task, coming from a context that isn't an activity.
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        context.startActivity(intent);
    }

    public static void setJob(Context context, int jobId, boolean isScheduled,
            boolean resumesApp) {
        Jobs.set(context, jobId, isScheduled, resumesApp);
    }

    /* Wakes the scheduler at `time`, in ms since the epoch, even from Doze. */
    public static void wakeAt(Context context, long time) {
        AlarmManager alarms = context.getSystemService(AlarmManager.class);
        PendingIntent wake = InteractionIntents.wakeIntent(context);
        if (Build.VERSION.SDK_INT < 31 || alarms.canScheduleExactAlarms()) {
            alarms.setExactAndAllowWhileIdle(AlarmManager.RTC_WAKEUP, time, wake);
        } else {
            // Without SCHEDULE_EXACT_ALARM, Android picks a time near it.
            alarms.setAndAllowWhileIdle(AlarmManager.RTC_WAKEUP, time, wake);
        }
    }

    public static void cancelWake(Context context) {
        context.getSystemService(AlarmManager.class).cancel(InteractionIntents.wakeIntent(context));
    }

    /* Without an activity to ask from, the standing state is the answer. */
    public static void requestPermission(Context context, long callback) {
        if (context instanceof Activity) {
            NotificationPermissionFragment.request((Activity) context, callback);
        } else {
            rustPermissionCallback(callback, areNotificationsEnabled(context));
        }
    }

    /* In fallback mode, a tap may have started the activity before we were listening. */
    public static void checkCurrentActivity(Context context) {
        if (context instanceof Activity && !InteractionIntents.isToolkitMode()) {
            ActivationWatcher.checkCurrent((Activity) context);
        }
    }

    public static Object parse(Intent intent) {
        return InteractionIntents.parse(intent);
    }

    public static boolean holdOnExpiring(Object hold, long callback) {
        return ((InteractionReceiver.Hold) hold).setOnExpiring(callback);
    }

    public static long finishHold(Object hold) {
        return ((InteractionReceiver.Hold) hold).finish();
    }

    /*
     * Creates the channel, or refreshes its name and description; Android keeps its first group.
     * Importance is only set at creation, since an app can only lower it later, and for good.
     */
    private static String ensureChannel(
            NotificationManager manager, String[] channel, int urgency, boolean bypassDnd) {
        String id;
        String name;
        String description = null;
        String groupId = null;
        String groupName = null;
        if (channel != null) {
            id = channel[0];
            name = channel[1];
            description = channel[2];
            groupId = channel[3];
            groupName = channel[4];
        } else if (bypassDnd) {
            id = DEFAULT_CHANNEL_IDS[urgency] + BYPASS_DND_CHANNEL_ID_SUFFIX;
            name = DEFAULT_CHANNEL_NAMES[urgency] + BYPASS_DND_CHANNEL_NAME_SUFFIX;
        } else {
            id = DEFAULT_CHANNEL_IDS[urgency];
            name = DEFAULT_CHANNEL_NAMES[urgency];
        }
        String given = name + "\u0000" + description + "\u0000" + groupId + "\u0000" + groupName;
        long accessChanges;
        synchronized (channels) {
            if (given.equals(channels.get(id)) && (!bypassDnd || bypassingChannels.contains(id))) {
                return id;
            }
            accessChanges = policyAccessChanges;
        }
        NotificationChannel existing = manager.getNotificationChannel(id);
        int importance = existing != null ? existing.getImportance() : IMPORTANCES[urgency];
        NotificationChannel created = new NotificationChannel(id, name, importance);
        if (description != null) {
            created.setDescription(description);
        }
        if (groupId != null) {
            manager.createNotificationChannelGroup(
                    new NotificationChannelGroup(groupId, groupName));
            created.setGroup(groupId);
        }
        // Android takes this on every call while we have Do Not Disturb access and the user
        // hasn't changed the channel, so we never ask it to turn the bypass off.
        boolean asksToBypass = bypassDnd || (existing != null && existing.canBypassDnd());
        created.setBypassDnd(asksToBypass);
        manager.createNotificationChannel(created);
        synchronized (channels) {
            channels.put(id, given);
            // Access that changed meanwhile may have come too late for this call.
            if (asksToBypass && accessChanges == policyAccessChanges) {
                bypassingChannels.add(id);
            }
        }
        return id;
    }

    /*
     * From Android 9 on, each message shows its image inline, and `imagePath` goes with the newest
     * message if that has none. Before that, System UI draws no message images, so the newest one,
     * else `imagePath`, becomes the large icon, which later versions hide or show as an avatar.
     */
    @SuppressWarnings("deprecation")
    private static void setMessagingStyle(
            Context context, Notification.Builder builder, String conversationName,
            boolean isGroup, String conversationIconPath, String imagePath, String[] senderIds,
            String[] senderNames, String[] senderIcons, String[] texts, long[] timestamps,
            String[] messageImages) {
        Notification.MessagingStyle style;
        int newest = texts.length - 1;
        if (Build.VERSION.SDK_INT >= 28) {
            Person user = new Person.Builder().setName(USER_NAME).build();
            style = new Notification.MessagingStyle(user);
            HashMap<String, Person> senders = new HashMap<String, Person>();
            ArrayList<String> copies = new ArrayList<String>();
            for (int i = 0; i < texts.length; i++) {
                Person sender = senders.get(senderIds[i]);
                if (sender == null) {
                    // In a group, someone without an avatar gets their initials, not the group's.
                    String iconPath = senderIcons[i] != null
                            ? senderIcons[i]
                            : isGroup ? null : conversationIconPath;
                    Bitmap avatar = Images.decodeLargeIcon(context, iconPath);
                    // Android 15 and newer leave it empty in a one-to-one chat.
                    if (avatar == null && !isGroup && Build.VERSION.SDK_INT >= 35) {
                        avatar = Images.drawAvatar(context, senderNames[i]);
                    }
                    Person.Builder person = new Person.Builder()
                            .setKey(senderIds[i])
                            .setName(senderNames[i]);
                    if (avatar != null) {
                        person.setIcon(Images.icon(avatar));
                    }
                    sender = person.build();
                    senders.put(senderIds[i], sender);
                }
                Notification.MessagingStyle.Message message =
                        new Notification.MessagingStyle.Message(texts[i], timestamps[i], sender);
                String path = messageImages[i] == null && i == newest
                        ? imagePath
                        : messageImages[i];
                // The text then only shows where the image can't.
                MessageImages.Copy copy = MessageImages.share(context, path);
                if (copy != null) {
                    message.setData(copy.mimeType, copy.uri);
                    copies.add(copy.name);
                }
                style.addMessage(message);
            }
            style.setGroupConversation(isGroup);
            MessageImages.keep(builder, copies);
        } else {
            // Android 8.x has no Person, but the name-based style still shows the conversation.
            style = new Notification.MessagingStyle(USER_NAME);
            for (int i = 0; i < texts.length; i++) {
                style.addMessage(texts[i], timestamps[i], senderNames[i]);
            }
            Bitmap image = Images.decodeLargeIcon(
                    context, messageImages[newest] != null ? messageImages[newest] : imagePath);
            if (image != null) {
                builder.setLargeIcon(image);
            }
        }
        if (isGroup) {
            style.setConversationTitle(conversationName);
        }
        builder.setStyle(style);
    }
}
