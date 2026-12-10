/* This file is compiled by build.rs. */

package robius.notifications;

import android.app.Activity;
import android.app.Fragment;
import android.app.FragmentManager;
import android.content.pm.PackageManager;
import android.os.Build;
import android.os.Bundle;
import android.util.Log;

import java.util.ArrayList;

/*
 * Headless fragment that asks for POST_NOTIFICATIONS (Android 13+). `Fragment.requestPermissions`
 * routes the result back here, so the host activity needs no permission plumbing of its own.
 */
// The framework's fragments, since the crate can't depend on AndroidX.
@SuppressWarnings("deprecation")
public final class NotificationPermissionFragment extends Fragment {
    private static final int REQUEST_CODE = 0x4e74;
    private static final String HOST_TAG = "robius.notifications.PermissionHost";
    private static final String TAG = "robius.notifications.NotificationPermissionFragment";
    private static final String POST_NOTIFICATIONS = "android.permission.POST_NOTIFICATIONS";

    /* The request whose prompt is up or about to be, which later requests join. UI thread only. */
    private static NotificationPermissionFragment inFlight;

    /* Boxed Rust callbacks waiting for this request's answer; each gets it exactly once. */
    private final ArrayList<Long> waiters = new ArrayList<Long>();
    private boolean isLaunched;
    private boolean isCompleted;
    private Fragment host;
    private FragmentManager manager;
    private FragmentManager.FragmentLifecycleCallbacks lifecycle;

    /* Required for Fragment transactions; this fragment is never saved for restoration. */
    public NotificationPermissionFragment() {}

    /* Asks without blocking; `callback` gets the answer on the UI thread. */
    static void request(final Activity activity, final long callback) {
        activity.runOnUiThread(() -> requestOnUiThread(activity, callback));
    }

    private static void requestOnUiThread(Activity activity, long callback) {
        NotificationPermissionFragment fragment = null;
        try {
            // There's no prompt before Android 13, and nothing to ask once it's granted.
            boolean isGranted = Build.VERSION.SDK_INT >= 33
                    && activity.checkSelfPermission(POST_NOTIFICATIONS)
                            == PackageManager.PERMISSION_GRANTED;
            if (Build.VERSION.SDK_INT < 33 || isGranted) {
                boolean isEnabled = Notifications.areNotificationsEnabled(activity);
                Notifications.rustPermissionCallback(callback, isEnabled);
                return;
            }
            if (inFlight != null && !inFlight.isCompleted) {
                inFlight.waiters.add(callback);
                return;
            }
            if (activity.isFinishing() || activity.isDestroyed()) {
                Notifications.rustPermissionCallback(callback, false);
                return;
            }
            FragmentManager manager = activity.getFragmentManager();
            // An empty host restored after the process died.
            Fragment leftover = manager.findFragmentByTag(HOST_TAG);
            if (leftover != null) {
                manager.beginTransaction().remove(leftover).commitNowAllowingStateLoss();
            }
            fragment = new NotificationPermissionFragment();
            fragment.waiters.add(callback);
            fragment.manager = manager;
            fragment.host = new Fragment();
            fragment.lifecycle = fragment.hostLifecycle();
            manager.registerFragmentLifecycleCallbacks(fragment.lifecycle, false);
            inFlight = fragment;
            manager.beginTransaction().add(fragment.host, HOST_TAG).commitNowAllowingStateLoss();
            fragment.host.getChildFragmentManager().beginTransaction()
                    .add(fragment, TAG).commitNowAllowingStateLoss();
        } catch (RuntimeException e) {
            Log.w(Notifications.TAG, "Couldn't ask for permission to show notifications", e);
            if (fragment == null) {
                Notifications.rustPermissionCallback(callback, false);
            } else {
                fragment.deliver(false);
                if (fragment.host.isAdded()) {
                    fragment.removeHost();
                } else {
                    fragment.unregisterLifecycle();
                }
            }
        }
    }

    private FragmentManager.FragmentLifecycleCallbacks hostLifecycle() {
        return new FragmentManager.FragmentLifecycleCallbacks() {
            @Override
            public void onFragmentSaveInstanceState(FragmentManager fm, Fragment f, Bundle state) {
                // This fragment comes from an in-memory dex the activity's class loader can't
                // restore, so only our plain host is saved, and empty.
                if (f == host) {
                    state.clear();
                }
            }

            @Override
            public void onFragmentDetached(FragmentManager fm, Fragment f) {
                if (f == host) {
                    unregisterLifecycle();
                }
            }
        };
    }

    private void unregisterLifecycle() {
        if (lifecycle != null) {
            manager.unregisterFragmentLifecycleCallbacks(lifecycle);
            lifecycle = null;
        }
    }

    @Override
    public void onResume() {
        super.onResume();
        if (isCompleted) {
            removeHost();
            return;
        }
        if (!isLaunched) {
            isLaunched = true;
            try {
                requestPermissions(new String[] { POST_NOTIFICATIONS }, REQUEST_CODE);
            } catch (RuntimeException e) {
                Log.w(Notifications.TAG, "Couldn't ask for permission to show notifications", e);
                deliver(false);
                removeHost();
            }
        }
    }

    @Override
    public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] results) {
        if (requestCode != REQUEST_CODE) {
            return;
        }
        // An empty array means the request was interrupted, which counts as denied.
        deliver(results.length > 0 && results[0] == PackageManager.PERMISSION_GRANTED);
        removeHost();
    }

    @Override
    public void onDestroy() {
        super.onDestroy();
        // Nothing is retained, so an activity going away ends the request for everyone waiting.
        deliver(false);
    }

    private void deliver(boolean isGranted) {
        if (isCompleted) {
            return;
        }
        isCompleted = true;
        if (inFlight == this) {
            inFlight = null;
        }
        for (long callback : waiters) {
            Notifications.rustPermissionCallback(callback, isGranted);
        }
        waiters.clear();
    }

    private void removeHost() {
        // Can be called from a fragment lifecycle callback, so it's not committed right away.
        if (host != null && host.isAdded()) {
            manager.beginTransaction().remove(host).commitAllowingStateLoss();
        }
    }
}
