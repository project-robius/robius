/* This file is compiled by build.rs. */

package robius.notifications;

import android.app.Notification;
import android.content.Context;
import android.content.res.Resources;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.drawable.AdaptiveIconDrawable;
import android.graphics.drawable.Icon;
import android.util.Log;

/* Image files decoded no bigger than they're shown, and the status bar icon. */
final class Images {
    private static volatile Icon statusIcon;
    /* The fallback small icon's resource id, once resolved. */
    private static volatile int fallbackSmallIcon;

    private Images() {}

    /*
     * Decodes `path` halved for as long as its longer side stays at least `target`, or returns null
     * if it can't.
     */
    static Bitmap decode(String path, int target) {
        if (path == null || target <= 0) {
            return null;
        }
        try {
            BitmapFactory.Options bounds = new BitmapFactory.Options();
            bounds.inJustDecodeBounds = true;
            BitmapFactory.decodeFile(path, bounds);
            if (bounds.outWidth <= 0 || bounds.outHeight <= 0) {
                return null;
            }
            int longer = Math.max(bounds.outWidth, bounds.outHeight);
            int sampleSize = 1;
            while (longer / (sampleSize * 2) >= target) {
                sampleSize *= 2;
            }
            BitmapFactory.Options options = new BitmapFactory.Options();
            options.inSampleSize = sampleSize;
            return BitmapFactory.decodeFile(path, options);
        } catch (RuntimeException | OutOfMemoryError e) {
            // A picture too big for the memory left costs the notification only the picture.
            Log.w(Notifications.TAG, "Couldn't decode a notification image", e);
            return null;
        }
    }

    /* The size of a notification's large icon, which person avatars share. */
    static Bitmap decodeLargeIcon(Context context, String path) {
        Resources resources = context.getResources();
        int size = Math.max(
                resources.getDimensionPixelSize(android.R.dimen.notification_large_icon_width),
                resources.getDimensionPixelSize(android.R.dimen.notification_large_icon_height));
        return decode(path, size);
    }

    static Icon icon(Bitmap bitmap) {
        return bitmap != null ? Icon.createWithBitmap(bitmap) : null;
    }

    /* Keeps the app's status bar icon; bytes Android can't decode leave the fallback in place. */
    static void setStatusIcon(byte[] png) {
        if (BitmapFactory.decodeByteArray(png, 0, png.length) == null) {
            Log.w(Notifications.TAG, "Android can't decode the app's status icon, so notifications"
                    + " show a fallback icon in the status bar");
            return;
        }
        statusIcon = Icon.createWithData(png, 0, png.length);
    }

    static void setSmallIcon(Context context, Notification.Builder builder) {
        Icon icon = statusIcon;
        if (icon != null) {
            builder.setSmallIcon(icon);
            return;
        }
        // Otherwise the launcher icon, unless it's adaptive: that renders as a solid blob in the
        // status bar and crashes the system UI on Android 8.0.
        int resolved = fallbackSmallIcon;
        if (resolved == 0) {
            resolved = android.R.drawable.ic_dialog_info;
            int launcherIcon = context.getApplicationInfo().icon;
            if (launcherIcon != 0) {
                try {
                    if (!(context.getDrawable(launcherIcon) instanceof AdaptiveIconDrawable)) {
                        resolved = launcherIcon;
                    }
                } catch (Resources.NotFoundException e) {
                    Log.w(Notifications.TAG, "Couldn't load the app's icon for notifications", e);
                }
            }
            fallbackSmallIcon = resolved;
        }
        builder.setSmallIcon(resolved);
    }
}
