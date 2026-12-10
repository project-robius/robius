/* This file is compiled by build.rs. */

package robius.notifications;

import android.app.job.JobInfo;
import android.app.job.JobScheduler;
import android.content.ComponentName;
import android.content.Context;
import android.content.pm.PackageManager;
import android.os.Build;
import android.util.Log;

/*
 * The job that starts the app again to finish work it couldn't, once there's a network, also after
 * the process died or the device rebooted. The toolkit's job service hands it to Rust by its id.
 */
final class PendingWork {
    private static final String RECEIVE_BOOT_COMPLETED =
            "android.permission.RECEIVE_BOOT_COMPLETED";
    private static boolean hasLoggedMissingService;

    private PendingWork() {}

    static void set(Context context, int jobId, boolean hasPendingWork) {
        String jobService = InteractionIntents.jobService();
        if (jobService == null) {
            if (hasPendingWork && !hasLoggedMissingService) {
                hasLoggedMissingService = true;
                Log.w(Notifications.TAG, "The app has no job service, so unfinished notification"
                        + " work waits for its next start");
            }
            return;
        }
        JobScheduler scheduler = context.getSystemService(JobScheduler.class);
        if (!hasPendingWork) {
            scheduler.cancel(jobId);
            return;
        }
        JobInfo.Builder job = new JobInfo.Builder(jobId, new ComponentName(context, jobService))
                .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY);
        // Persisting it needs the permission, without which `schedule` throws.
        boolean canPersist = context.checkSelfPermission(RECEIVE_BOOT_COMPLETED)
                == PackageManager.PERMISSION_GRANTED;
        if (canPersist) {
            job.setPersisted(true);
        }
        if (Build.VERSION.SDK_INT >= 31) {
            // Android's way to send a message soon, which also gets past Doze's network limits.
            job.setExpedited(true);
            if (scheduler.schedule(job.build()) == JobScheduler.RESULT_SUCCESS) {
                return;
            }
            // Out of expedited quota, so a regular job does.
            job.setExpedited(false);
        }
        if (scheduler.schedule(job.build()) != JobScheduler.RESULT_SUCCESS) {
            throw new IllegalStateException(
                    "JobScheduler refused the job for unfinished notification work");
        }
    }
}
