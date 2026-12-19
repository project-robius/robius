/* This file is compiled by build.rs. */

package robius.push;

import android.content.Intent;

/*
 * What Rust reads of an intent from a distributor or Google Play services, with null for what
 * it lacks. Any app can send to the app's exported receiver, and reading extras that hold a bad
 * parcel throws, so each extra is read on its own.
 */
final class Received {
    private static final String ACTION_FCM_MESSAGE = "com.google.android.c2dm.intent.RECEIVE";
    private static final String ACTION_FCM_REGISTRATION = "com.google.android.c2dm.intent.REGISTRATION";
    /* Google Play services' subtype for Web Push, before the token it was registered with. */
    private static final String WEB_PUSH_SUBTYPE_PREFIX = "wp:";

    String action;
    /* The registration's token: UnifiedPush's, or the one in Google Play services' subtype. */
    String token;
    String endpoint;
    /* The message id the sender wants acknowledged. */
    String id;
    String reason;
    /* The distributor UnifiedPush says to use instead. */
    String distributor;
    byte[] message;
    /* Google Play services' "<kid>:<FCM token>", or its error. */
    String registrationId;
    String error;
    /* Google Play services' kind of message, null for data. */
    String messageType;

    private Received() {}

    static Received parse(Intent intent) {
        Received received = new Received();
        received.action = intent.getAction();
        if (ACTION_FCM_MESSAGE.equals(received.action)) {
            String subtype = getString(intent, "subtype");
            if (subtype != null && subtype.startsWith(WEB_PUSH_SUBTYPE_PREFIX)) {
                received.token = subtype.substring(WEB_PUSH_SUBTYPE_PREFIX.length());
            }
            received.message = getBytes(intent, "rawData");
            received.id = getFcmMessageId(intent);
            received.messageType = getString(intent, "message_type");
        } else if (ACTION_FCM_REGISTRATION.equals(received.action)) {
            received.registrationId = getString(intent, "registration_id");
            received.error = getString(intent, "error");
        } else {
            received.token = getString(intent, "token");
            received.endpoint = getString(intent, "endpoint");
            received.id = getString(intent, "id");
            received.reason = getString(intent, "reason");
            // AND_3.1 names it `useDistributor`, and earlier connectors read `newDistributor`.
            received.distributor = getString(intent, "useDistributor");
            if (received.distributor == null) {
                received.distributor = getString(intent, "newDistributor");
            }
            received.message = getBytes(intent, "bytesMessage");
        }
        return received;
    }

    /* The id Google Play services wants acknowledged, as Firebase reads it. */
    static String getFcmMessageId(Intent intent) {
        String id = getString(intent, "google.message_id");
        return id != null ? id : getString(intent, "message_id");
    }

    static String getString(Intent intent, String name) {
        try {
            return intent.getStringExtra(name);
        } catch (RuntimeException e) {
            return null;
        }
    }

    private static byte[] getBytes(Intent intent, String name) {
        try {
            return intent.getByteArrayExtra(name);
        } catch (RuntimeException e) {
            return null;
        }
    }
}
