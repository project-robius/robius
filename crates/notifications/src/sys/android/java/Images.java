/* This file is compiled by build.rs. */

package robius.notifications;

import android.app.Notification;
import android.content.Context;
import android.content.res.Configuration;
import android.content.res.Resources;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.ColorSpace;
import android.graphics.Paint;
import android.graphics.drawable.AdaptiveIconDrawable;
import android.graphics.drawable.Icon;
import android.util.Log;

import java.util.regex.Matcher;
import java.util.regex.Pattern;

/* Image files decoded no bigger than they're shown, drawn avatars, and the status bar icon. */
final class Images {
    /* The first letter or emoji of a name, with all that belongs to it. */
    private static final Pattern INITIAL = Pattern.compile("(?=[\\p{L}\\p{So}])\\X");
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

    /*
     * API 31+. The avatar that Android draws in a group for someone without one: the first letter
     * of `name`, or a silhouette if it has none, on the accent color, in a shade of their own.
     */
    static Bitmap drawAvatar(Context context, String name) {
        Resources resources = context.getResources();
        int nightMode = resources.getConfiguration().uiMode & Configuration.UI_MODE_NIGHT_MASK;
        int accent = context.getColor(nightMode == Configuration.UI_MODE_NIGHT_YES
                ? android.R.color.system_accent1_200
                : android.R.color.system_accent1_600);
        // Android's own formula, so that a person looks the same here as in a group.
        double luminance = Color.luminance(accent);
        double shift = Math.abs(name.hashCode()) % 5 / 4.0 - 0.5
                + Math.max(0.3 - luminance, 0) - Math.max(luminance - 0.7, 0);
        ColorSpace lab = ColorSpace.get(ColorSpace.Named.CIE_LAB);
        float[] shade = Color.valueOf(accent).convert(lab).getComponents();
        shade[0] = Math.max(0, Math.min(100, shade[0] - (int) (shift * 60)));
        int background = Color.valueOf(shade, lab).toArgb();

        int size = resources.getDimensionPixelSize(android.R.dimen.notification_large_icon_width);
        float center = size / 2f;
        Bitmap avatar = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888);
        Canvas canvas = new Canvas(avatar);
        Paint paint = new Paint(Paint.ANTI_ALIAS_FLAG);
        paint.setColor(background);
        canvas.drawCircle(center, center, center, paint);
        paint.setColor(Color.luminance(background) > 0.5 ? Color.BLACK : Color.WHITE);
        Matcher initial = INITIAL.matcher(name);
        if (initial.find()) {
            paint.setTextAlign(Paint.Align.CENTER);
            paint.setTextSize(center);
            float baseline = center - (paint.ascent() + paint.descent()) / 2;
            canvas.drawText(initial.group(), center, baseline, paint);
        } else {
            canvas.drawCircle(center, size * 0.37f, size * 0.14f, paint);
            canvas.drawArc(size * 0.24f, size * 0.56f, size * 0.76f, size * 0.94f, 180, 180, true,
                    paint);
        }
        return avatar;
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
