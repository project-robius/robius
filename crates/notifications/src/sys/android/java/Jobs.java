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
 * The crate's jobs, which the toolkit's job service hands to Rust by their id. One resumes the app:
 * it starts the app again to finish work it couldn't, once there's a network, also after the
 * process died or the device rebooted. The other keeps the app running for work of its own, so it
 * starts right away.
 */
final class Jobs {
    private static final String RECEIVE_BOOT_COMPLETED =
            "android.permission.RECEIVE_BOOT_COMPLETED";
    private static boolean hasLoggedMissingService;

    private Jobs() {}

    static void set(Context context, int jobId, boolean isScheduled, boolean resumesApp) {
        String jobService = InteractionIntents.jobService();
        if (jobService == null) {
            if (isScheduled && !hasLoggedMissingService) {
                hasLoggedMissingService = true;
                Log.w(Notifications.TAG, "The app has no job service, so unfinished notification"
                        + " work waits for its next start");
            }
            return;
        }
        JobScheduler scheduler = context.getSystemService(JobScheduler.class);
        if (!isScheduled) {
            scheduler.cancel(jobId);
            return;
        }
        JobInfo.Builder job = new JobInfo.Builder(jobId, new ComponentName(context, jobService));
        if (resumesApp) {
            job.setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY);
            // Persisting it needs the permission, without which `schedule` throws.
            boolean canPersist = context.checkSelfPermission(RECEIVE_BOOT_COMPLETED)
                    == PackageManager.PERMISSION_GRANTED;
            if (canPersist) {
                job.setPersisted(true);
            }
        } else if (Build.VERSION.SDK_INT < 29) {
            // These versions take no job that waits for nothing, so its time is up right away.
            job.setOverrideDeadline(0);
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
