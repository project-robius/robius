package dev.robius.speech;

import android.Manifest;
import android.app.Activity;
import android.app.Application;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.media.AudioFormat;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.speech.RecognitionListener;
import android.speech.RecognizerIntent;
import android.speech.SpeechRecognizer;
import java.io.IOException;
import java.text.DateFormatSymbols;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;

/**
 * One dictation session, driving the system SpeechRecognizer.
 *
 * This is loaded from the crate's embedded DEX, so an app doesn't need a custom
 * Activity or any Java of its own. Everything here runs on the main looper,
 * except for the callbacks from `Microphone`.
 */
public final class NativeSpeech implements RecognitionListener, Application.ActivityLifecycleCallbacks, Microphone.Listener {
    private static final Handler MAIN = new Handler(Looper.getMainLooper());
    private static final HashMap<Long, NativeSpeech> SESSIONS = new HashMap<>();
    private static native void event(long id, int kind, String text, float level);
    // Error kinds, matching `codes` in lib.rs.
    private static final int ERR_OTHER = 5;
    private static final int ERR_PERMISSION = 6;
    private static final int ERR_UNAVAILABLE = 7;
    private static final int ERR_LANGUAGE = 8;
    private static final int ERR_AUDIO = 9;

    private final Activity activity;
    private final long id;
    private final String locale;
    private final boolean preferOnDevice;
    private SpeechRecognizer recognizer;
    // Records for the recognizer, unless that has to record by itself.
    private Microphone microphone;
    // How often the recognizer reported a sound level without reading our audio.
    private int otherLevels;
    private SpeechPermissionFragment permissionRequest;
    private boolean listening = true;
    private boolean awaitingResult;
    private boolean started;
    private boolean disposed;
    // Which recognizer to use, as not all of them have every language:
    // the on-device one (0), the general one offline (1), or the general one online (2).
    private int fallback;
    private boolean askedForPermission;
    private int recognizerGeneration;
    private int transientFailures;
    private static final int MAX_TRANSIENT_RETRIES = 3;
    private String pending = "";
    // The part of `pending` that the recognizer won't revise anymore.
    private String segments = "";
    // After how many words of `pending` the recognizer heard a pause.
    private final HashSet<Integer> pauses = new HashSet<>();
    private final Runnable showPending = () -> showPending();
    private final Runnable restart = () -> listen();
    private final Runnable finalTimeout = () -> finish();

    private NativeSpeech(Activity activity, long id, String locale, boolean preferOnDevice) {
        this.activity = activity;
        this.id = id;
        this.locale = locale;
        this.preferOnDevice = preferOnDevice;
    }

    public static boolean supported(Activity activity) {
        // Querying the service does not start it or request any permission.
        return SpeechRecognizer.isRecognitionAvailable(activity) || onDeviceAvailable(activity);
    }

    private static boolean onDeviceAvailable(Context context) {
        if (Build.VERSION.SDK_INT < 31) return false;
        try {
            return (Boolean) SpeechRecognizer.class.getMethod("isOnDeviceRecognitionAvailable", Context.class)
                .invoke(null, context);
        } catch (ReflectiveOperationException | RuntimeException error) {
            return false;
        }
    }

    public static void start(Activity activity, long id, String locale, boolean preferOnDevice) {
        MAIN.post(() -> {
            NativeSpeech session = new NativeSpeech(activity, id, locale, preferOnDevice);
            SESSIONS.put(id, session);
            session.begin();
        });
    }

    public static void stop(long id, boolean cancel) {
        MAIN.post(() -> {
            NativeSpeech session = SESSIONS.get(id);
            if (session == null) return;
            session.listening = false;
            if (cancel) {
                session.dispose();
            } else if (session.microphone != null) {
                session.microphone.finish();
                MAIN.postDelayed(session.finalTimeout, 3000);
            } else if (!session.awaitingResult) {
                session.finish();
            } else {
                try {
                    session.recognizer.stopListening();
                    MAIN.postDelayed(session.finalTimeout, 3000);
                } catch (RuntimeException error) {
                    session.finish();
                }
            }
        });
    }

    // Called by the Rust side. Whether a lowercase word is spelled right, unlike "i'm" or "monday".
    // Other names count as words, too, as Android can't tell: Gboard's spell checker accepts "kevin",
    // and which words it corrects to a capital letter depends on the keyboard's languages.
    static boolean isWord(long id, String word) {
        NativeSpeech session = SESSIONS.get(id);
        Locale locale = session == null || session.locale == null || session.locale.isEmpty()
            ? Locale.getDefault() : Locale.forLanguageTag(session.locale);
        String language = locale.getLanguage(), letters = word.split("\\P{L}", 2)[0];
        if (language.equals("en") && letters.length() == 1) return letters.equals("a");
        // In these languages, the lowercase form of "I" isn't the "i" that this word starts with.
        if ((language.equals("tr") || language.equals("az")) && letters.startsWith("i")) return false;
        if (letters.equals("may")) return true; // Usually the verb, not the month.
        DateFormatSymbols dates = DateFormatSymbols.getInstance(locale);
        for (String[] names : new String[][] { dates.getWeekdays(), dates.getMonths() }) {
            for (String name : names) {
                if (name.equalsIgnoreCase(letters) && !name.equals(letters)) return false;
            }
        }
        return true;
    }

    private void begin() {
        if (activity.isFinishing() || activity.isDestroyed()) {
            // Bound to this discarded Activity, not to the device.
            fail("The application is no longer active.");
            return;
        }
        if (activity.checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
            // Ask once, then resume from the top. The guard also stops a recognizer
            // that reports the permission as missing even after a grant from looping.
            if (askedForPermission) {
                fail("Allow microphone access in Android settings to use speech input.", ERR_PERMISSION);
                return;
            }
            askedForPermission = true;
            permissionRequest = SpeechPermissionFragment.request(activity, outcome -> {
                if (disposed) return;
                permissionRequest = null;
                if (outcome == SpeechPermissionFragment.Outcome.GRANTED) {
                    begin();
                } else if (outcome == SpeechPermissionFragment.Outcome.CANCELLED) {
                    finish();
                } else {
                    fail("Microphone access is needed for speech input.", ERR_PERMISSION);
                }
            });
            return;
        }
        try {
            activity.getApplication().registerActivityLifecycleCallbacks(this);
            if (Build.VERSION.SDK_INT >= 33) {
                microphone = new Microphone(this);
                microphone.start();
            }
            listen();
        } catch (RuntimeException error) {
            fail("Unable to start the system speech recognition service.", ERR_UNAVAILABLE);
        }
    }

    private SpeechRecognizer createRecognizer() {
        if (preferOnDevice && fallback == 0 && onDeviceAvailable(activity)) {
            try {
                SpeechRecognizer deviceRecognizer = (SpeechRecognizer) SpeechRecognizer.class
                    .getMethod("createOnDeviceSpeechRecognizer", Context.class).invoke(null, activity);
                if (deviceRecognizer != null) return deviceRecognizer;
            } catch (ReflectiveOperationException | RuntimeException error) {
                // Some vendor services advertise on-device support without providing it.
            }
        }
        fallback = Math.max(fallback, 1);
        return SpeechRecognizer.isRecognitionAvailable(activity)
            ? SpeechRecognizer.createSpeechRecognizer(activity) : null;
    }

    private void listen() {
        // The microphone can still have audio after the user stopped it.
        if (disposed || (!listening && microphone == null)) return;
        pending = "";
        Intent intent = new Intent(RecognizerIntent.ACTION_RECOGNIZE_SPEECH);
        intent.putExtra(RecognizerIntent.EXTRA_LANGUAGE_MODEL, RecognizerIntent.LANGUAGE_MODEL_FREE_FORM);
        intent.putExtra(RecognizerIntent.EXTRA_PARTIAL_RESULTS, true);
        intent.putExtra(RecognizerIntent.EXTRA_MAX_RESULTS, 1);
        if (locale != null && !locale.isEmpty()) intent.putExtra(RecognizerIntent.EXTRA_LANGUAGE, locale);
        // On older devices this is a preference: the installed system service may ignore it.
        intent.putExtra(RecognizerIntent.EXTRA_PREFER_OFFLINE, preferOnDevice && fallback < 2);
        try {
            if (microphone != null) {
                // Constants from API 33, which this may not be compiled with.
                String source = "android.speech.extra.AUDIO_SOURCE";
                intent.putExtra(source, microphone.connect());
                intent.putExtra("android.speech.extra.AUDIO_SOURCE_SAMPLING_RATE", Microphone.SAMPLE_RATE);
                intent.putExtra("android.speech.extra.AUDIO_SOURCE_ENCODING", AudioFormat.ENCODING_PCM_16BIT);
                intent.putExtra("android.speech.extra.AUDIO_SOURCE_CHANNEL_COUNT", 1);
                // Keep listening until the audio ends, and add punctuation.
                intent.putExtra("android.speech.extra.SEGMENTED_SESSION", source);
                intent.putExtra("android.speech.extra.ENABLE_FORMATTING", "quality");
            }
            if (recognizer == null) recognizer = createRecognizer();
            if (recognizer == null) {
                fail("No speech recognition service is installed on this device.", ERR_UNAVAILABLE);
                return;
            }
            // Each attempt gets a new listener generation. Late callbacks from
            // an utterance or cancelled client must not affect its successor.
            installListener();
            awaitingResult = true;
            recognizer.startListening(intent);
        } catch (IOException | RuntimeException error) {
            fail("Unable to start microphone recording for speech input.", ERR_AUDIO);
        }
    }

    private void installListener() {
        // Destroyed services can still have Binder callbacks queued. Keep those
        // from committing an old hypothesis after switching to the fallback.
        final int generation = ++recognizerGeneration;
        recognizer.setRecognitionListener(new RecognitionListener() {
            private boolean current() { return !disposed && generation == recognizerGeneration; }
            @Override public void onReadyForSpeech(Bundle params) {
                if (current()) NativeSpeech.this.onReadyForSpeech(params);
            }
            @Override public void onBeginningOfSpeech() {
                if (current()) NativeSpeech.this.onBeginningOfSpeech();
            }
            @Override public void onRmsChanged(float rms) {
                if (current()) NativeSpeech.this.onRmsChanged(rms);
            }
            @Override public void onBufferReceived(byte[] buffer) {}
            @Override public void onEndOfSpeech() {
                if (current()) NativeSpeech.this.onEndOfSpeech();
            }
            @Override public void onError(int error) {
                if (current()) NativeSpeech.this.onError(error);
            }
            @Override public void onResults(Bundle results) {
                if (current()) NativeSpeech.this.onResults(results);
            }
            @Override public void onPartialResults(Bundle results) {
                if (current()) NativeSpeech.this.onPartialResults(results);
            }
            // These two override methods from API 33, which this may not be compiled with.
            public void onSegmentResults(Bundle results) {
                if (current()) NativeSpeech.this.onSegmentResults(results);
            }
            public void onEndOfSegmentedSession() {
                if (current()) NativeSpeech.this.onEndOfSegmentedSession();
            }
            @Override public void onEvent(int type, Bundle params) {}
        });
    }

    private String transcript(Bundle results) {
        ArrayList<String> values = results.getStringArrayList(SpeechRecognizer.RESULTS_RECOGNITION);
        return values == null || values.isEmpty() || values.get(0) == null ? "" : values.get(0);
    }

    // Whether `text` is `previous` with words cut off the end, comparing words loosely.
    private static boolean isShortenedRevision(String previous, String text) {
        List<String> old = looseWords(previous), cut = looseWords(text);
        return !cut.isEmpty() && cut.size() < old.size() && old.subList(0, cut.size()).equals(cut);
    }

    // Words ignoring case and surrounding punctuation, as the Rust side compares them.
    private static List<String> looseWords(String text) {
        List<String> words = new ArrayList<>();
        for (String word : text.trim().split("\\s+")) {
            String loose = word.replaceAll("^[^\\p{L}\\p{N}]+|[^\\p{L}\\p{N}]+$", "").toLowerCase(Locale.ROOT);
            if (!loose.isEmpty()) words.add(loose);
        }
        return words;
    }

    // Splits `text` in front of each word.
    private static String[] words(String text) {
        return text.split("(?<=\\s)(?=\\S)");
    }

    // Recognizers capitalize the first word after a pause, even in the middle of a sentence.
    // A zero character in front of it tells the Rust side.
    private void send(int kind, String text) {
        StringBuilder marked = new StringBuilder();
        int count = 0;
        for (String word : words(text)) {
            if (pauses.contains(count++)) marked.append('\0');
            marked.append(word);
        }
        event(id, kind, marked.toString(), 0);
    }

    private void showPending() {
        send(1, pending);
    }

    private void commitPending() {
        MAIN.removeCallbacks(showPending);
        if (!pending.isEmpty()) send(2, pending);
        pending = "";
        segments = "";
        pauses.clear();
    }

    private void nextUtterance() {
        awaitingResult = false;
        event(id, 3, null, 0);
        if (listening) MAIN.postDelayed(restart, 150);
        else finish();
    }

    // Some recognizers can't use our microphone, so they have to use their own.
    private void releaseMicrophone() {
        if (disposed || microphone == null) return;
        microphone.release();
        microphone = null;
        ++recognizerGeneration;
        try { recognizer.cancel(); } catch (RuntimeException ignored) {}
        MAIN.removeCallbacks(restart);
        commitPending();
        nextUtterance();
    }

    private void retryTransientError(int error) {
        commitPending();
        if (transientFailures >= MAX_TRANSIENT_RETRIES) {
            fail("The system speech service is still unavailable. Try again in a moment.");
            return;
        }
        ++recognizerGeneration;
        // These errors can mean that its Binder connection has died. Recreate
        // that client after releasing the old one, preserving on-device choice.
        if (error != SpeechRecognizer.ERROR_RECOGNIZER_BUSY) {
            try { recognizer.cancel(); } catch (RuntimeException ignored) {}
            try { recognizer.destroy(); } catch (RuntimeException ignored) {}
            recognizer = null;
        }
        event(id, 3, null, 0);
        MAIN.removeCallbacks(restart);
        // Do not reset this on onReadyForSpeech: a broken service can report
        // ready and fail repeatedly without ever completing an utterance.
        MAIN.postDelayed(restart, 500L << transientFailures++);
    }

    private void finish() {
        if (disposed) return;
        commitPending();
        dispose();
        event(id, 4, null, 0);
    }

    private void fail(String message) {
        fail(message, ERR_OTHER);
    }

    private void fail(String message, int kind) {
        if (disposed) return;
        // Keep the words already shown before reporting the error.
        commitPending();
        dispose();
        event(id, kind, message, 0);
    }

    private void dispose() {
        if (disposed) return;
        disposed = true;
        listening = false;
        MAIN.removeCallbacks(restart);
        MAIN.removeCallbacks(finalTimeout);
        MAIN.removeCallbacks(showPending);
        if (microphone != null) microphone.release();
        SESSIONS.remove(id);
        if (permissionRequest != null) {
            permissionRequest.cancel();
            permissionRequest = null;
        }
        activity.getApplication().unregisterActivityLifecycleCallbacks(this);
        if (recognizer != null) {
            try { recognizer.cancel(); } catch (RuntimeException ignored) {}
            try { recognizer.destroy(); } catch (RuntimeException ignored) {}
            recognizer = null;
        }
    }

    @Override public void onReadyForSpeech(Bundle params) {
        if (disposed || !listening || !awaitingResult || started) return;
        if (microphone == null) {
            started = true;
            event(id, 0, null, 0);
        } else {
            awaitReading(recognizerGeneration, 100);
        }
    }
    // Checks whether the recognizer uses our microphone. It can take seconds to load its model first.
    private void awaitReading(int generation, int attempts) {
        if (disposed || !listening || generation != recognizerGeneration) return;
        if (microphone.isBeingRead()) {
            started = true;
            event(id, 0, null, 0);
        } else if (attempts > 0) {
            MAIN.postDelayed(() -> awaitReading(generation, attempts - 1), 50);
        } else {
            releaseMicrophone();
        }
    }
    @Override public void onMicrophoneFailed() {
        MAIN.post(() -> releaseMicrophone());
    }
    @Override public void onMicrophoneLevel(float level) {
        MAIN.post(() -> {
            if (!disposed && listening && started) event(id, 3, null, level);
        });
    }
    @Override public void onBeginningOfSpeech() {
        if (!pending.isEmpty()) pauses.add(words(pending).length);
    }
    @Override public void onRmsChanged(float rms) {
        if (disposed || !listening) return;
        if (microphone != null) {
            // It's hearing something, but not from us. The first level can come before any audio.
            if (!started && !microphone.isBeingRead() && ++otherLevels > 3) releaseMicrophone();
            return;
        }
        event(id, 3, null, Float.isNaN(rms) ? 0 : Math.max(0, Math.min(1, rms / 10.0f)));
    }
    @Override public void onBufferReceived(byte[] buffer) {}
    @Override public void onEndOfSpeech() {
        if (!disposed && microphone == null) event(id, 3, null, 0);
    }
    @Override public void onPartialResults(Bundle results) {
        if (disposed || !awaitingResult || results == null) return;
        String text = segments + transcript(results);
        if (text.isEmpty() || text.equals(pending)) return;
        pending = text;
        if (microphone != null) {
            // Every word is the end of a sentence until the next one arrives, so wait for a pause.
            text = text.replaceAll("[.?!\u3002\uff1f\uff01]+$", "");
            MAIN.removeCallbacks(showPending);
            MAIN.postDelayed(showPending, 700);
        }
        send(1, text);
    }
    public void onSegmentResults(Bundle results) {
        if (disposed || !awaitingResult || results == null) return;
        transientFailures = 0;
        segments += transcript(results);
        // Any words that come after this segment are still in `pending`, until the next result has them.
        if (isShortenedRevision(pending, segments)) return;
        pending = segments;
        MAIN.removeCallbacks(showPending);
        showPending();
    }
    public void onEndOfSegmentedSession() {
        if (disposed || !awaitingResult) return;
        commitPending();
        nextUtterance();
    }
    @Override public void onResults(Bundle results) {
        if (disposed || !awaitingResult) return;
        awaitingResult = false;
        transientFailures = 0;
        String text = results == null ? "" : segments + transcript(results);
        // A final that only cuts words off the end of the last partial keeps them.
        if (!text.isEmpty() && !isShortenedRevision(pending, text)) pending = text;
        commitPending();
        nextUtterance();
    }
    @Override public void onError(int error) {
        if (disposed || !awaitingResult) return;
        awaitingResult = false;
        if (error == SpeechRecognizer.ERROR_NO_MATCH || error == SpeechRecognizer.ERROR_SPEECH_TIMEOUT) {
            transientFailures = 0;
            commitPending();
            nextUtterance();
            return;
        }
        boolean isTransient = error == SpeechRecognizer.ERROR_RECOGNIZER_BUSY
            || error == SpeechRecognizer.ERROR_CLIENT || error == 11; // ERROR_SERVER_DISCONNECTED (API 31)
        if (!listening && !(isTransient && microphone != null)) {
            finish();
            return;
        }
        if (microphone != null) {
            if (error == SpeechRecognizer.ERROR_AUDIO) {
                releaseMicrophone();
                return;
            }
            if (pending.isEmpty()) microphone.rewind();
        }
        if (isTransient) {
            retryTransientError(error);
            return;
        }
        // On-device recognition may exist without a model for the requested
        // language. Let the regular native service handle it when available.
        if ((error == 12 || error == 13) && preferOnDevice && fallback < 2
                && SpeechRecognizer.isRecognitionAvailable(activity)) {
            ++fallback;
            try {
                ++recognizerGeneration;
                recognizer.destroy();
                recognizer = SpeechRecognizer.createSpeechRecognizer(activity);
                installListener();
                commitPending();
                nextUtterance();
                return;
            } catch (RuntimeException ignored) {
                // Continue with the actionable language error below.
            }
        }
        switch (error) {
            case SpeechRecognizer.ERROR_INSUFFICIENT_PERMISSIONS:
                fail("Allow microphone access in Android settings to use speech input.", ERR_PERMISSION); break;
            case SpeechRecognizer.ERROR_AUDIO:
                fail("The microphone is unavailable. Check whether another app is using it.", ERR_AUDIO); break;
            case SpeechRecognizer.ERROR_NETWORK:
            case SpeechRecognizer.ERROR_NETWORK_TIMEOUT:
                fail("The system speech service needs a network connection. Check your connection and try again."); break;
            case 12: // ERROR_LANGUAGE_NOT_SUPPORTED (API 31)
            case 13: // ERROR_LANGUAGE_UNAVAILABLE (API 31)
                fail("The system speech service does not have recognition support for this language.", ERR_LANGUAGE); break;
            default:
                fail("The system speech service stopped (error " + error + "). Try again.");
        }
    }
    @Override public void onEvent(int type, Bundle params) {}
    @Override public void onActivityPaused(Activity other) {
        if (other == activity) finish();
    }
    @Override public void onActivityDestroyed(Activity other) {
        if (other == activity) finish();
    }
    @Override public void onActivityCreated(Activity activity, Bundle state) {}
    @Override public void onActivityStarted(Activity activity) {}
    @Override public void onActivityResumed(Activity activity) {}
    @Override public void onActivityStopped(Activity activity) {}
    @Override public void onActivitySaveInstanceState(Activity activity, Bundle state) {}
}
