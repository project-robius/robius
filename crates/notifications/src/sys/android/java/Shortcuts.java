/* This file is compiled by build.rs. */

package robius.notifications;

import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.Person;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ShortcutInfo;
import android.content.pm.ShortcutManager;
import android.graphics.drawable.Icon;
import android.os.Build;
import android.util.Log;

import java.io.File;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Set;

/*
 * The long-lived launcher shortcut each conversation needs to show as one (Android 11+), and
 * removing those and the conversation's own channels again, both on the post queue's thread.
 */
final class Shortcuts {
    /* What this process published for each conversation, so an unchanged one isn't pushed again. */
    private static final HashMap<String, String> published = new HashMap<String, String>();

    private Shortcuts() {}

    /* API 30+. A failure only costs the conversation its place in the conversation section. */
    static void publish(Context context, String conversationId, String name, String iconPath) {
        String signature = name + "\u0000" + iconPath;
        // The icon file's stamp, so a new avatar at the same path is pushed too.
        if (iconPath != null) {
            File file = new File(iconPath);
            signature += "\u0000" + file.lastModified() + ":" + file.length();
        }
        if (signature.equals(published.get(conversationId))) {
            return;
        }
        try {
            ShortcutManager shortcuts = context.getSystemService(ShortcutManager.class);
            Intent[] intents = InteractionIntents.shortcutIntents(context, conversationId);
            if (shortcuts == null || intents == null) {
                return;
            }
            // Android shrinks a shortcut's icon to this size anyway.
            int size = Math.max(shortcuts.getIconMaxWidth(), shortcuts.getIconMaxHeight());
            Icon shortcutIcon = Images.icon(Images.decode(iconPath, size));
            Person.Builder person = new Person.Builder().setKey(conversationId).setName(name);
            ShortcutInfo.Builder shortcut = new ShortcutInfo.Builder(context, conversationId)
                    .setShortLabel(name)
                    .setLongLived(true)
                    .setCategories(
                            Collections.singleton(ShortcutInfo.SHORTCUT_CATEGORY_CONVERSATION))
                    .setIntents(intents);
            if (shortcutIcon != null) {
                person.setIcon(shortcutIcon);
                shortcut.setIcon(shortcutIcon);
            }
            shortcut.setPerson(person.build());
            // Updates in place per id, and makes room by rank when the launcher is full.
            shortcuts.pushDynamicShortcut(shortcut.build());
            published.put(conversationId, signature);
        } catch (RuntimeException e) {
            Log.w(Notifications.TAG, "Couldn't publish a conversation's shortcut", e);
        }
    }

    /* Removes a conversation's shortcuts and channels, or every conversation's for a null id. */
    static void remove(Context context, String conversationId) {
        if (Build.VERSION.SDK_INT < 30) {
            return;
        }
        if (conversationId == null) {
            published.clear();
        } else {
            published.remove(conversationId);
        }
        ShortcutManager shortcuts = context.getSystemService(ShortcutManager.class);
        if (shortcuts != null) {
            List<String> ids = new ArrayList<String>();
            List<String> pinned = new ArrayList<String>();
            int matches = ShortcutManager.FLAG_MATCH_DYNAMIC
                    | ShortcutManager.FLAG_MATCH_CACHED
                    | ShortcutManager.FLAG_MATCH_PINNED;
            for (ShortcutInfo shortcut : shortcuts.getShortcuts(matches)) {
                Set<String> categories = shortcut.getCategories();
                boolean isConversation = categories != null
                        && categories.contains(ShortcutInfo.SHORTCUT_CATEGORY_CONVERSATION);
                // A manifest's shortcuts can't be removed or disabled, and asking throws.
                if (!isConversation
                        || shortcut.isImmutable()
                        || (conversationId != null && !conversationId.equals(shortcut.getId()))) {
                    continue;
                }
                ids.add(shortcut.getId());
                if (shortcut.isPinned()) {
                    pinned.add(shortcut.getId());
                }
            }
            if (!ids.isEmpty()) {
                shortcuts.removeLongLivedShortcuts(ids);
            }
            // The user pinned these, so they stay on the home screen, but no longer open anything.
            if (!pinned.isEmpty()) {
                shortcuts.disableShortcuts(pinned);
            }
        }
        NotificationManager manager = context.getSystemService(NotificationManager.class);
        for (NotificationChannel channel : manager.getNotificationChannels()) {
            String channelConversation = channel.getConversationId();
            if (channelConversation != null
                    && (conversationId == null || conversationId.equals(channelConversation))) {
                manager.deleteNotificationChannel(channel.getId());
            }
        }
    }
}
