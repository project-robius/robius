/* This file is compiled by build.rs. */

package robius.push;

import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.ServiceConnection;
import android.content.pm.PackageInfo;
import android.content.pm.PackageManager;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.os.Message;
import android.os.Messenger;
import android.os.RemoteException;
import android.util.Log;

import java.util.ArrayList;
import java.util.LinkedHashMap;

/*
 * Google Play services' Messenger IPC, through which Firebase registers for FCM and acknowledges
 * its messages. The entry points post to one thread, which owns all the state below.
 */
final class Gms {
    private static final String PACKAGE = "com.google.android.gms";
    private static final String ACTION_REGISTER = "com.google.android.c2dm.intent.REGISTER";
    /* Only the real Google Play services holds it, which Firebase checks too. */
    private static final String SEND_PERMISSION = "com.google.android.c2dm.permission.SEND";
    /* The first versions with the Messenger IPC, and with RPC_ACK. */
    private static final long MIN_VERSION = 12_000_000L;
    private static final long MIN_VERSION_FOR_RPC_ACK = 233_700_000L;
    private static final int WHAT_SEND = 1;
    private static final int WHAT_BROADCAST_ACK = 2;
    private static final int WHAT_RPC_ACK = 3;
    /* As long as Firebase waits, for the binding and for each reply. */
    private static final long TIMEOUT_MS = 30_000;
    /* How long the binding outlives the last request, since acks tend to follow each other. */
    private static final long IDLE_MS = 5_000;

    /* Errors of our own, which Rust maps next to the ones Google Play services gives. */
    private static final String ERROR_UNSUPPORTED = "UNSUPPORTED";
    private static final String ERROR_UNAVAILABLE = "UNAVAILABLE";
    private static final String ERROR_TIMEOUT = "TIMEOUT";
    private static final String ERROR_INVALID_REPLY = "INVALID_REPLY";

    private static final class Request {
        final int what;
        final Bundle data;
        final boolean isOneWay;
        /* Rust's callback for the reply, or 0. */
        final long callback;
        int id;
        boolean isSent;
        Runnable timeout;

        Request(int what, Bundle data, boolean isOneWay, long callback) {
            this.what = what;
            this.data = data;
            this.isOneWay = isOneWay;
            this.callback = callback;
        }
    }

    /* Set once, under the class lock. */
    private static Handler handler;
    private static Messenger replies;

    /* Only touched on the handler's thread. */
    private static Context appContext;
    private static ServiceConnection connection;
    private static Messenger service;
    private static final LinkedHashMap<Integer, Request> requests = new LinkedHashMap<>();
    private static int nextId = 1;
    private static final Runnable unbindIfIdle = Gms::unbindIfIdle;

    private Gms() {}

    @SuppressWarnings("deprecation")
    static boolean isAvailable(Context context) {
        if (getVersion(context) < MIN_VERSION) {
            return false;
        }
        PackageManager packageManager = context.getPackageManager();
        if (packageManager.checkPermission(SEND_PERMISSION, PACKAGE) != PackageManager.PERMISSION_GRANTED) {
            return false;
        }
        return packageManager.resolveService(buildServiceIntent(), 0) != null;
    }

    /* Registers `token` with the VAPID key `vapid`, and hands the reply to Rust's `callback`. */
    static void register(Context context, String token, String vapid, long callback) {
        submit(context, new Request(WHAT_SEND, buildRegistration(token, vapid, false), false, callback));
    }

    static void unregister(Context context, String token, String vapid) {
        submit(context, new Request(WHAT_SEND, buildRegistration(token, vapid, true), false, 0));
    }

    /* Tells Google Play services that a message's broadcast arrived. */
    static void acknowledge(Context context, Intent intent) {
        Bundle data = buildMessageData(intent);
        if (data != null) {
            data.putBoolean("supports_message_handled", true);
            submit(context, new Request(WHAT_BROADCAST_ACK, data, true, 0));
        }
    }

    /* Tells Google Play services that the app has the message, on versions that take it. */
    static void markHandled(Context context, Intent intent) {
        Bundle data = buildMessageData(intent);
        if (data != null && getVersion(context) >= MIN_VERSION_FOR_RPC_ACK) {
            submit(context, new Request(WHAT_RPC_ACK, data, true, 0));
        }
    }

    /* The extras Firebase sends, with the kid that comes back before the FCM token. */
    private static Bundle buildRegistration(String token, String vapid, boolean isDelete) {
        String subtype = "wp:" + token;
        Bundle data = new Bundle();
        data.putString("scope", "GCM");
        // Older versions read `sender`, newer ones `subscription`.
        data.putString("sender", vapid);
        data.putString("subscription", vapid);
        data.putString("X-subscription", vapid);
        data.putString("subtype", subtype);
        data.putString("X-subtype", subtype);
        data.putString("kid", (isDelete ? "2:" : "1:") + token);
        if (isDelete) {
            data.putString("delete", "1");
        }
        return data;
    }

    /* What acknowledges the message `intent` brought, or null if it has no id. */
    private static Bundle buildMessageData(Intent intent) {
        String id = Received.getFcmMessageId(intent);
        if (id == null || id.isEmpty()) {
            return null;
        }
        Bundle data = new Bundle();
        data.putString("google.message_id", id);
        try {
            if (intent.hasExtra("google.product_id")) {
                data.putInt("google.product_id", intent.getIntExtra("google.product_id", 0));
            }
        } catch (RuntimeException e) {
            // A bad parcel; the id alone still acknowledges it.
        }
        return data;
    }

    @SuppressWarnings("deprecation")
    private static long getVersion(Context context) {
        try {
            PackageInfo info = context.getPackageManager().getPackageInfo(PACKAGE, 0);
            if (info.applicationInfo != null && !info.applicationInfo.enabled) {
                return -1;
            }
            return Build.VERSION.SDK_INT >= 28 ? info.getLongVersionCode() : info.versionCode;
        } catch (PackageManager.NameNotFoundException e) {
            return -1;
        }
    }

    private static Intent buildServiceIntent() {
        return new Intent(ACTION_REGISTER).setPackage(PACKAGE);
    }

    private static void submit(Context context, final Request request) {
        final Context applicationContext = context.getApplicationContext();
        // The looper never quits, so this always posts.
        getHandler().post(() -> start(applicationContext, request));
    }

    private static synchronized Handler getHandler() {
        if (handler == null) {
            HandlerThread thread = new HandlerThread("robius-push-gms");
            thread.start();
            handler = new Handler(thread.getLooper()) {
                @Override
                public void handleMessage(Message message) {
                    onReply(message);
                }
            };
            replies = new Messenger(handler);
        }
        return handler;
    }

    private static void start(Context context, final Request request) {
        appContext = context;
        handler.removeCallbacks(unbindIfIdle);
        request.id = nextId++;
        requests.put(request.id, request);
        request.timeout = () -> onTimeout(request);
        handler.postDelayed(request.timeout, TIMEOUT_MS);
        if (service != null) {
            send(request);
        } else if (connection == null) {
            bind();
        }
    }

    private static void bind() {
        ServiceConnection newConnection = new ServiceConnection() {
            @Override
            public void onServiceConnected(ComponentName name, IBinder binder) {
                handler.post(() -> onConnected(this, binder));
            }

            @Override
            public void onServiceDisconnected(ComponentName name) {
                handler.post(() -> onLost(this));
            }

            @Override
            public void onBindingDied(ComponentName name) {
                handler.post(() -> onLost(this));
            }

            @Override
            public void onNullBinding(ComponentName name) {
                handler.post(() -> onLost(this));
            }
        };
        connection = newConnection;
        boolean isBinding;
        try {
            isBinding = appContext.bindService(buildServiceIntent(), newConnection, Context.BIND_AUTO_CREATE);
        } catch (RuntimeException e) {
            Log.w(Push.TAG, "couldn't bind to Google Play services", e);
            isBinding = false;
        }
        if (!isBinding) {
            fail(ERROR_UNAVAILABLE);
        }
    }

    private static void onConnected(ServiceConnection from, IBinder binder) {
        if (from != connection) {
            return;
        }
        try {
            if (!"android.os.IMessenger".equals(binder.getInterfaceDescriptor())) {
                Log.w(Push.TAG, "Google Play services gave a binder we can't talk to");
                fail(ERROR_UNAVAILABLE);
                return;
            }
        } catch (RemoteException e) {
            fail(ERROR_UNAVAILABLE);
            return;
        }
        service = new Messenger(binder);
        for (Request request : new ArrayList<>(requests.values())) {
            // A failed send fails every request.
            if (service == null) {
                break;
            }
            if (!request.isSent) {
                send(request);
            }
        }
    }

    private static void onLost(ServiceConnection from) {
        if (from == connection) {
            fail(ERROR_UNAVAILABLE);
        }
    }

    private static void send(Request request) {
        request.isSent = true;
        Bundle data = new Bundle();
        data.putBoolean("oneWay", request.isOneWay);
        data.putString("pkg", appContext.getPackageName());
        data.putBundle("data", request.data);
        Message message = Message.obtain();
        message.what = request.what;
        message.arg1 = request.id;
        message.replyTo = replies;
        message.setData(data);
        try {
            service.send(message);
        } catch (RemoteException e) {
            fail(ERROR_UNAVAILABLE);
        }
    }

    /* A reply, whose `arg1` is the id of the request it answers. */
    private static void onReply(Message message) {
        Request request = requests.get(message.arg1);
        if (request == null) {
            return;
        }
        String registrationId = null;
        String error = null;
        try {
            Bundle data = message.getData();
            if (data.getBoolean("unsupported", false)) {
                error = ERROR_UNSUPPORTED;
            } else if (request.isOneWay) {
                if (!data.getBoolean("ack", false)) {
                    error = ERROR_INVALID_REPLY;
                }
            } else {
                Bundle reply = data.getBundle("data");
                if (reply != null) {
                    registrationId = reply.getString("registration_id");
                    error = reply.getString("error");
                }
                // GCM answered deletes with `unregistered`, which still means success.
                boolean isUnregistered = reply != null && reply.containsKey("unregistered");
                if (registrationId == null && error == null && !isUnregistered) {
                    error = ERROR_INVALID_REPLY;
                }
            }
        } catch (RuntimeException e) {
            error = ERROR_INVALID_REPLY;
        }
        finish(request, registrationId, error);
    }

    private static void onTimeout(Request request) {
        if (service == null) {
            // The binding never came up, so it's dropped for the next request to retry.
            fail(ERROR_TIMEOUT);
        } else {
            finish(request, null, ERROR_TIMEOUT);
        }
    }

    /* Unbinds and fails every request, which the next request after that binds again for. */
    private static void fail(String error) {
        ServiceConnection lost = connection;
        connection = null;
        service = null;
        if (lost != null) {
            try {
                appContext.unbindService(lost);
            } catch (RuntimeException e) {
                // It wasn't bound after all.
            }
        }
        for (Request request : new ArrayList<>(requests.values())) {
            finish(request, null, error);
        }
    }

    private static void finish(Request request, String registrationId, String error) {
        if (requests.remove(request.id) != request) {
            return;
        }
        handler.removeCallbacks(request.timeout);
        if (request.callback != 0) {
            try {
                Push.rustGmsReply(request.callback, registrationId, error);
            } catch (RuntimeException | LinkageError e) {
                Log.e(Push.TAG, "couldn't hand Google Play services' reply to Rust", e);
            }
        } else if (error != null) {
            Log.w(Push.TAG, "Google Play services request " + request.what + " failed: " + error);
        }
        if (requests.isEmpty()) {
            handler.postDelayed(unbindIfIdle, IDLE_MS);
        }
    }

    private static void unbindIfIdle() {
        if (requests.isEmpty() && connection != null) {
            ServiceConnection idle = connection;
            connection = null;
            service = null;
            try {
                appContext.unbindService(idle);
            } catch (RuntimeException e) {
                // It wasn't bound after all.
            }
        }
    }
}
