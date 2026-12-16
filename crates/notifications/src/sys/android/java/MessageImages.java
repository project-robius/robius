/* This file is compiled by build.rs. */

package robius.notifications;

import android.app.Notification;
import android.app.NotificationManager;
import android.content.ContentResolver;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.pm.ProviderInfo;
import android.graphics.BitmapFactory;
import android.net.Uri;
import android.os.ParcelFileDescriptor;
import android.os.PatternMatcher;
import android.os.SystemClock;
import android.service.notification.StatusBarNotification;
import android.system.Os;
import android.system.StructStat;
import android.util.Log;
import android.webkit.MimeTypeMap;

import java.io.File;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.StandardCopyOption;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
import java.util.WeakHashMap;

/*
 * Copies of message images, which System UI reads through the app's own provider from Android 9
 * on: `<cache dir>/robius-notifications/<name>` as
 * `content://<package name>.robius.notifications/robius-notifications/<name>` (see the README).
 */
final class MessageImages {
    /* Names the copies a notification shows, so they stay while it shows, across runs too. */
    private static final String EXTRA_IMAGES = "robius.notifications.extra.IMAGES";
    private static final String AUTHORITY_SUFFIX = ".robius.notifications";
    /* The copies' folder in the cache dir, which is also the first segment of their URIs. */
    private static final String FOLDER = "robius-notifications";
    /* NMS grants System UI each notification's URIs, but some OEM builds need a grant of ours. */
    private static final String SYSTEM_UI = "com.android.systemui";
    private static final long PRUNE_AGE_MS = 60 * 60 * 1000;
    private static final long PRUNE_INTERVAL_MS = 10 * 60 * 1000;

    /* The copy of each version of a file this run shared, by the hash its name starts with. */
    private static final HashMap<String, Copy> shared = new HashMap<String, Copy>();
    /* The copies of every builder that's still around: queued, about to be, or kept for later. */
    private static final WeakHashMap<Notification.Builder, Kept> kept =
            new WeakHashMap<Notification.Builder, Kept>();
    /* The copies shared since a cancel of everything was last asked for. */
    private static final HashSet<String> sharedSinceCancel = new HashSet<String>();
    /* Null until the provider is checked, then whether it passed. */
    private static Boolean isProviderUsable;
    /* The paths the provider may grant access to, or null or empty for any. */
    private static PatternMatcher[] grantablePaths;
    private static long lastPruneAt = Long.MIN_VALUE / 2;

    private MessageImages() {}

    /* A copy as a message shows it. */
    static final class Copy {
        final String name;
        final String mimeType;
        final Uri uri;

        Copy(String name, String mimeType, Uri uri) {
            this.name = name;
            this.mimeType = mimeType;
            this.uri = uri;
        }
    }

    /* The copies a builder's notification shows, and whether its post left the queue. */
    private static final class Kept {
        final String[] names;
        boolean isDequeued;

        Kept(String[] names) {
            this.names = names;
        }
    }

    /*
     * The copy of the image at `path` that System UI can read, or null to leave the image out:
     * without a provider that works, or for a file Android can't decode. API 28+.
     */
    static synchronized Copy share(Context context, String path) {
        if (path == null) {
            return null;
        }
        try {
            return makeCopy(context, path);
        } catch (RuntimeException e) {
            // A message's image costs the notification only that image.
            Log.w(Notifications.TAG, "Couldn't share a message's image, so it's left out", e);
            return null;
        }
    }

    /* Records the copies `builder`'s notification shows, which stay while either is around. */
    static synchronized void keep(Notification.Builder builder, List<String> names) {
        if (names.isEmpty()) {
            return;
        }
        String[] copies = names.toArray(new String[0]);
        builder.getExtras().putStringArray(EXTRA_IMAGES, copies);
        kept.put(builder, new Kept(copies));
    }

    /* `builder`'s post left the queue, so it went out or never will. */
    static synchronized void dequeue(Notification.Builder builder) {
        Kept copies = kept.get(builder);
        if (copies != null) {
            copies.isDequeued = true;
        }
    }

    /* A cancel of everything was asked for, on the thread that shares copies. */
    static synchronized void startCancel() {
        sharedSinceCancel.clear();
    }

    /*
     * Once everything is cancelled, deletes the copies that no post still waiting to go out uses,
     * whatever their age. One shared since the cancel was asked for counts as used, since its
     * post may not be queued yet.
     */
    static synchronized void deleteUnused(Context context) {
        File cacheDir = context.getCacheDir();
        File[] files = cacheDir != null ? new File(cacheDir, FOLDER).listFiles() : null;
        if (files == null) {
            return;
        }
        HashSet<String> used = new HashSet<String>(sharedSinceCancel);
        for (Kept copies : kept.values()) {
            if (!copies.isDequeued) {
                Collections.addAll(used, copies.names);
            }
        }
        for (File file : files) {
            if (isCopyName(file.getName()) && !used.contains(file.getName())) {
                deleteCopy(context, file);
            }
        }
    }

    private static Copy makeCopy(Context context, String path) {
        File cacheDir = context.getCacheDir();
        if (cacheDir == null || !checkProvider(context)) {
            return null;
        }
        File folder = new File(cacheDir, FOLDER);
        pruneIfDue(context, folder);
        File source = new File(path);
        long length = source.length();
        // Named for the file and its version, so a changed file gets a copy of its own.
        String hash = hash(path + "|" + length + "|" + source.lastModified());
        Copy copy = shared.get(hash);
        boolean isNew = copy == null;
        if (isNew) {
            BitmapFactory.Options bounds = new BitmapFactory.Options();
            bounds.inJustDecodeBounds = true;
            BitmapFactory.decodeFile(path, bounds);
            // The provider types a copy by its extension.
            String extension = bounds.outMimeType != null
                    ? MimeTypeMap.getSingleton().getExtensionFromMimeType(bounds.outMimeType)
                    : null;
            if (extension == null || bounds.outWidth <= 0 || bounds.outHeight <= 0) {
                Log.w(Notifications.TAG,
                        "Android can't decode a message's image, so it's left out");
                return null;
            }
            String name = hash + "." + extension;
            copy = new Copy(name, bounds.outMimeType, buildUri(context, name));
            // NMS throws on a URI the app can't grant, which would lose the whole notification.
            if (!isGrantable(copy.uri)) {
                disable("the app's provider can't grant access to " + copy.uri.getPath());
                return null;
            }
        }
        File file = new File(folder, copy.name);
        // One cut short, like by a crash, or that the system cleared, is written again.
        if (!file.isFile() || file.length() != length) {
            if (!write(source, file)) {
                return null;
            }
        } else {
            // Its age counts from its latest use.
            file.setLastModified(System.currentTimeMillis());
        }
        if (isNew) {
            if (!isServed(context, copy.uri, file)) {
                file.delete();
                disable("the app's provider doesn't serve " + FOLDER + " in the cache dir");
                return null;
            }
            try {
                context.grantUriPermission(
                        SYSTEM_UI, copy.uri, Intent.FLAG_GRANT_READ_URI_PERMISSION);
            } catch (RuntimeException e) {
                // NMS grants it for each notification anyway.
            }
            shared.put(hash, copy);
        }
        sharedSinceCancel.add(copy.name);
        return copy;
    }

    /* Checks the provider once a run: the app's own, not exported, and able to grant access. */
    @SuppressWarnings("deprecation") // `resolveContentProvider(String, int)`, for API < 33.
    private static boolean checkProvider(Context context) {
        if (isProviderUsable != null) {
            return isProviderUsable;
        }
        String authority = context.getPackageName() + AUTHORITY_SUFFIX;
        ProviderInfo provider = context.getPackageManager().resolveContentProvider(
                authority, PackageManager.GET_URI_PERMISSION_PATTERNS);
        // Any app can declare an authority that no installed app has, so the one with this
        // authority may be another app's.
        if (provider == null || !context.getPackageName().equals(provider.packageName)) {
            disable("the app has no provider with the authority " + authority);
        } else if (provider.exported) {
            disable("the app's provider is exported, which would let any app read them");
        } else if (!provider.grantUriPermissions) {
            disable("the app's provider can't grant access to them");
        } else {
            grantablePaths = provider.uriPermissionPatterns;
            isProviderUsable = true;
        }
        return isProviderUsable;
    }

    /* Leaves message images out for the rest of the run, which it logs once. */
    private static void disable(String reason) {
        if (isProviderUsable == null || isProviderUsable) {
            Log.w(Notifications.TAG, "Message images are left out, since " + reason
                    + " (see the robius-notifications README)");
        }
        isProviderUsable = false;
    }

    /* Some Android versions, like 16, report no patterns as an empty array rather than null. */
    private static boolean isGrantable(Uri uri) {
        if (grantablePaths == null || grantablePaths.length == 0) {
            return true;
        }
        for (PatternMatcher pattern : grantablePaths) {
            if (pattern != null && pattern.match(uri.getPath())) {
                return true;
            }
        }
        return false;
    }

    /* Whether the provider gives back `file` for `uri`, as it would to System UI. */
    private static boolean isServed(Context context, Uri uri, File file) {
        try (ParcelFileDescriptor served =
                context.getContentResolver().openFileDescriptor(uri, "r")) {
            if (served == null) {
                return false;
            }
            StructStat servedStat = Os.fstat(served.getFileDescriptor());
            StructStat fileStat = Os.stat(file.getPath());
            return servedStat.st_dev == fileStat.st_dev && servedStat.st_ino == fileStat.st_ino;
        } catch (Exception e) {
            return false;
        }
    }

    private static boolean write(File source, File file) {
        try {
            File folder = file.getParentFile();
            if (!folder.isDirectory() && !folder.mkdirs()) {
                throw new IOException("couldn't create " + folder);
            }
            Files.copy(source.toPath(), file.toPath(), StandardCopyOption.REPLACE_EXISTING);
            return true;
        } catch (IOException | RuntimeException e) {
            file.delete();
            Log.w(Notifications.TAG, "Couldn't copy a message's image, so it's left out", e);
            return false;
        }
    }

    /*
     * Deletes the copies that no notification shows or is about to, unused for an hour, at most
     * every ten minutes. The hour also covers a post NMS doesn't list yet.
     */
    private static void pruneIfDue(Context context, File folder) {
        long now = SystemClock.elapsedRealtime();
        if (now - lastPruneAt < PRUNE_INTERVAL_MS) {
            return;
        }
        lastPruneAt = now;
        File[] files = folder.listFiles();
        if (files == null) {
            return;
        }
        long cutoff = System.currentTimeMillis() - PRUNE_AGE_MS;
        ArrayList<File> old = new ArrayList<File>();
        for (File file : files) {
            if (isCopyName(file.getName()) && file.lastModified() < cutoff) {
                old.add(file);
            }
        }
        if (old.isEmpty()) {
            return;
        }
        HashSet<String> used = new HashSet<String>();
        for (Kept copies : kept.values()) {
            Collections.addAll(used, copies.names);
        }
        StatusBarNotification[] active;
        try {
            active = context.getSystemService(NotificationManager.class).getActiveNotifications();
        } catch (RuntimeException e) {
            active = null;
        }
        // Without NMS's list, any of them may still show.
        if (active == null) {
            return;
        }
        for (StatusBarNotification sbn : active) {
            String[] names = sbn.getNotification().extras.getStringArray(EXTRA_IMAGES);
            if (names != null) {
                Collections.addAll(used, names);
            }
        }
        for (File file : old) {
            if (!used.contains(file.getName())) {
                deleteCopy(context, file);
            }
        }
    }

    /* Deletes a copy after taking back System UI's access to it, and forgets it was shared. */
    private static void deleteCopy(Context context, File file) {
        String name = file.getName();
        try {
            context.revokeUriPermission(SYSTEM_UI, buildUri(context, name),
                    Intent.FLAG_GRANT_READ_URI_PERMISSION);
        } catch (RuntimeException e) {
            // It only lets System UI read a file that's gone.
        }
        if (file.delete()) {
            shared.remove(name.substring(0, name.indexOf('.')));
            sharedSinceCancel.remove(name);
        }
    }

    /* Only the names copies get, so the app's own files in the folder stay. */
    private static boolean isCopyName(String name) {
        return name.matches("[0-9a-f]{16}\\.[0-9a-z]+");
    }

    private static Uri buildUri(Context context, String name) {
        return new Uri.Builder()
                .scheme(ContentResolver.SCHEME_CONTENT)
                .authority(context.getPackageName() + AUTHORITY_SUFFIX)
                .appendPath(FOLDER)
                .appendPath(name)
                .build();
    }

    /* 64-bit FNV-1a, in 16 hex digits. */
    private static String hash(String key) {
        long hash = 0xcbf29ce484222325L;
        for (byte b : key.getBytes(StandardCharsets.UTF_8)) {
            hash = (hash ^ (b & 0xff)) * 0x100000001b3L;
        }
        return String.format(Locale.ROOT, "%016x", hash);
    }
}
