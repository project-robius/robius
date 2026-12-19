/* This file is compiled by build.rs. */

package robius.push;

import android.app.PendingIntent;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ActivityInfo;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.util.Log;

import java.util.ArrayList;
import java.util.Collections;
import java.util.HashSet;
import java.util.List;

/*
 * Everything Rust calls. Failures reach Rust as exceptions, which it logs with their stack traces.
 */
final class Push {
    static final String TAG = "robius.push";

    private static final String DISTRIBUTOR_ACTION_PREFIX = "org.unifiedpush.android.distributor.";
    private static final String ACTION_REGISTER = DISTRIBUTOR_ACTION_PREFIX + "REGISTER";
    private static final String ACTION_UNREGISTER = DISTRIBUTOR_ACTION_PREFIX + "UNREGISTER";
    private static final String ACTION_MESSAGE_ACK = DISTRIBUTOR_ACTION_PREFIX + "MESSAGE_ACK";
    /* Distributors on UnifiedPush AND_2 only send messages as bytes to apps that list this. */
    private static final String FEATURE_BYTES_MESSAGE = DISTRIBUTOR_ACTION_PREFIX + "feature.BYTES_MESSAGE";
    /* The link whose default handler is the distributor the user picked. */
    private static final String LINK = "unifiedpush://link";

    private Push() {}

    /* Whether the app's manifest has a receiver that other apps can send `action` to. */
    static boolean hasReceiver(Context context, String action) {
        Intent intent = new Intent(action).setPackage(context.getPackageName());
        for (ResolveInfo info : queryBroadcastReceivers(context, intent)) {
            if (info.activityInfo != null && info.activityInfo.exported) {
                return true;
            }
        }
        return false;
    }

    /* The installed distributors as package and name pairs, sorted by name. */
    static String[] getDistributors(Context context) {
        PackageManager packageManager = context.getPackageManager();
        String ownPackage = context.getPackageName();
        HashSet<String> packages = new HashSet<>();
        ArrayList<String[]> distributors = new ArrayList<>();
        for (ResolveInfo info : queryBroadcastReceivers(context, new Intent(ACTION_REGISTER))) {
            ActivityInfo receiver = info.activityInfo;
            if (receiver == null
                    || !receiver.exported
                    || ownPackage.equals(receiver.packageName)
                    || !packages.add(receiver.packageName)) {
                continue;
            }
            // A receiver behind a permission we don't hold would never get our broadcasts.
            if (receiver.permission != null
                    && context.checkSelfPermission(receiver.permission) != PackageManager.PERMISSION_GRANTED) {
                continue;
            }
            CharSequence label = packageManager.getApplicationLabel(receiver.applicationInfo);
            String name = label != null && label.length() > 0 ? label.toString() : receiver.packageName;
            distributors.add(new String[] {receiver.packageName, name});
        }
        Collections.sort(distributors, (a, b) -> a[1].compareToIgnoreCase(b[1]));
        String[] pairs = new String[distributors.size() * 2];
        for (int i = 0; i < distributors.size(); i++) {
            pairs[2 * i] = distributors.get(i)[0];
            pairs[2 * i + 1] = distributors.get(i)[1];
        }
        return pairs;
    }

    /* The package that opens UnifiedPush's link, which is the distributor the user picked, if any. */
    @SuppressWarnings("deprecation")
    static String getDefaultDistributor(Context context) {
        Intent intent = new Intent(Intent.ACTION_VIEW, Uri.parse(LINK));
        ResolveInfo info = context.getPackageManager().resolveActivity(intent, PackageManager.MATCH_DEFAULT_ONLY);
        if (info == null || info.activityInfo == null) {
            return null;
        }
        // Android's chooser, from package "android", answers when there's no default.
        return info.activityInfo.packageName;
    }

    static boolean isGmsAvailable(Context context) {
        return Gms.isAvailable(context);
    }

    static String getStateDir(Context context) {
        return context.getNoBackupFilesDir().getAbsolutePath();
    }

    /* Sends UnifiedPush's REGISTER to `distributor`; `description` and `vapid` may be null. */
    static void register(Context context, String distributor, String token, String description, String vapid) {
        Intent intent = new Intent(ACTION_REGISTER).setPackage(distributor);
        intent.putExtra("token", token);
        // `features` and `application` are for distributors on AND_2.
        intent.putExtra("features", new String[] {FEATURE_BYTES_MESSAGE});
        intent.putExtra("application", context.getPackageName());
        intent.putExtra("pi", buildIdentity(context));
        if (description != null) {
            intent.putExtra("message", description);
        }
        if (vapid != null) {
            intent.putExtra("vapid", vapid);
        }
        sendSharingIdentity(context, intent);
    }

    static void unregister(Context context, String distributor, String token) {
        Intent intent = new Intent(ACTION_UNREGISTER).setPackage(distributor);
        intent.putExtra("token", token);
        intent.putExtra("pi", buildIdentity(context));
        sendSharingIdentity(context, intent);
    }

    /* Tells `distributor` that the intent with this message id arrived. */
    static void acknowledge(Context context, String distributor, String token, String id) {
        Intent intent = new Intent(ACTION_MESSAGE_ACK).setPackage(distributor);
        intent.putExtra("token", token);
        intent.putExtra("id", id);
        context.sendBroadcast(intent);
    }

    static Received parse(Intent intent) {
        return Received.parse(intent);
    }

    static void gmsRegister(Context context, String token, String vapid, long callback) {
        Gms.register(context, token, vapid, callback);
    }

    static void gmsUnregister(Context context, String token, String vapid) {
        Gms.unregister(context, token, vapid);
    }

    static void gmsAcknowledge(Context context, Intent intent) {
        Gms.acknowledge(context, intent);
    }

    static void gmsMarkHandled(Context context, Intent intent) {
        Gms.markHandled(context, intent);
    }

    /* Hands Google Play services' reply to `gmsRegister` to Rust. */
    static native void rustGmsReply(long callback, String registrationId, String error);

    @SuppressWarnings("deprecation")
    private static List<ResolveInfo> queryBroadcastReceivers(Context context, Intent intent) {
        return context.getPackageManager().queryBroadcastReceivers(intent, 0);
    }

    /*
     * Tells distributors before Android 14 who sends a REGISTER or UNREGISTER: they read the
     * creator of this.
     */
    private static PendingIntent buildIdentity(Context context) {
        Intent intent = new Intent("org.unifiedpush.dummy_app");
        return PendingIntent.getBroadcast(context, 0, intent, PendingIntent.FLAG_IMMUTABLE);
    }

    /*
     * Sends `intent` so that the receiver can read who sent it, as Android 14 lets apps do and
     * distributors expect there. The API is newer than the SDK we build with, so it's reflected.
     */
    private static void sendSharingIdentity(Context context, Intent intent) {
        if (Build.VERSION.SDK_INT >= 34) {
            try {
                Class<?> optionsClass = Class.forName("android.app.BroadcastOptions");
                Object options = optionsClass.getMethod("makeBasic").invoke(null);
                optionsClass.getMethod("setShareIdentityEnabled", boolean.class).invoke(options, true);
                Bundle bundle = (Bundle) optionsClass.getMethod("toBundle").invoke(options);
                Context.class
                        .getMethod("sendBroadcast", Intent.class, String.class, Bundle.class)
                        .invoke(context, intent, null, bundle);
                return;
            } catch (ReflectiveOperationException | RuntimeException e) {
                Log.w(TAG, "couldn't share the app's identity with the distributor", e);
            }
        }
        context.sendBroadcast(intent);
    }
}
