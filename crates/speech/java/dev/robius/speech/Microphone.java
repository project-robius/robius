package dev.robius.speech;

import android.media.AudioFormat;
import android.media.AudioRecord;
import android.media.MediaRecorder;
import android.os.ParcelFileDescriptor;
import android.os.Process;
import java.io.FileInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.ArrayDeque;
import java.util.Arrays;

/**
 * Records for the system SpeechRecognizer, but leaves out most of each pause.
 *
 * A recognizer that hears a longer pause capitalizes the next word, although the user may only have
 * been looking for it. We can undo that, but then we'd also undo the capital letters of names.
 */
final class Microphone extends Thread {
    /** Gets called on this thread. */
    interface Listener {
        void onMicrophoneLevel(float level);
        void onMicrophoneFailed();
    }

    static final int SAMPLE_RATE = 16000;
    private static final int FRAME_BYTES = SAMPLE_RATE / 50 * 2; // 20 ms.
    // How many frames of a pause to keep after speech and before it. Together with what `isSpeech`
    // adds, that's around 400 ms: a recognizer needs 300 ms to finish the last word, but takes
    // more than 450 ms as a pause.
    private static final int FRAMES_AFTER = 12;
    private static final int FRAMES_BEFORE = 7;

    private final Listener listener;
    private volatile boolean finished;
    private volatile boolean released;

    // The pipe to the current recognizer. `unread` only tells how much it still has to read.
    private ParcelFileDescriptor source;
    private InputStream unread;
    private OutputStream output;
    private long written;
    // What to write next, and up to 10 seconds of what was already written.
    private final ArrayDeque<byte[]> queue = new ArrayDeque<>();
    private final ArrayDeque<byte[]> sent = new ArrayDeque<>();

    private final ArrayDeque<byte[]> pause = new ArrayDeque<>();
    private int quietFrames;

    // Only used by `isSpeech`.
    private final double[] frameLevels = new double[5];
    private final double[] levels = new double[128];
    private int frames;
    private double low;
    private double voice;
    private double loudest;

    Microphone(Listener listener) {
        super("robius-speech-microphone");
        this.listener = listener;
        Arrays.fill(levels, Double.MAX_VALUE);
    }

    /**
     * Connects the next recognizer, which starts with what the last one didn't read,
     * and returns its audio source.
     */
    synchronized ParcelFileDescriptor connect() throws IOException {
        if (source != null) unsend(unread.available() / FRAME_BYTES);
        disconnect();
        sent.clear();
        written = 0;
        ParcelFileDescriptor[] pipe = ParcelFileDescriptor.createPipe();
        source = pipe[0];
        unread = new FileInputStream(source.getFileDescriptor());
        output = new ParcelFileDescriptor.AutoCloseOutputStream(pipe[1]);
        return source;
    }

    /** Disconnects a recognizer that didn't transcribe anything, so the next one gets the same audio. */
    synchronized void rewind() {
        disconnect();
        unsend(sent.size());
    }

    private void unsend(int frames) {
        while (frames-- > 0 && !sent.isEmpty()) queue.addFirst(sent.removeLast());
    }

    private synchronized void disconnect() {
        // The recognizer has its own copy of `source`.
        try { if (source != null) source.close(); } catch (IOException ignored) {}
        try { if (output != null) output.close(); } catch (IOException ignored) {}
        source = null;
        output = null;
    }

    /** Whether the recognizer uses our audio, which it doesn't have to. */
    synchronized boolean isBeingRead() {
        try {
            return source != null && unread.available() < written;
        } catch (IOException error) {
            return false;
        }
    }

    /** Stops recording. The recognizer still gets the rest, and then ends by itself. */
    void finish() {
        finished = true;
    }

    /** Stops everything. */
    void release() {
        finished = true;
        released = true;
    }

    @Override public void run() {
        Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO);
        AudioRecord recorder = null;
        try {
            int channel = AudioFormat.CHANNEL_IN_MONO, encoding = AudioFormat.ENCODING_PCM_16BIT;
            int buffer = Math.max(AudioRecord.getMinBufferSize(SAMPLE_RATE, channel, encoding), 50 * FRAME_BYTES);
            recorder = new AudioRecord(MediaRecorder.AudioSource.VOICE_RECOGNITION, SAMPLE_RATE, channel, encoding, buffer);
            recorder.startRecording();
            while (!finished) {
                byte[] frame = new byte[FRAME_BYTES];
                if (recorder.read(frame, 0, FRAME_BYTES) != FRAME_BYTES) throw new IOException("The microphone stopped.");
                add(frame);
                write();
            }
            recorder.stop();
            while (!released) {
                write();
                Thread.sleep(20);
            }
        } catch (IOException | InterruptedException | RuntimeException error) {
            if (!released) listener.onMicrophoneFailed();
        } finally {
            if (recorder != null) recorder.release();
            disconnect();
        }
    }

    private synchronized void add(byte[] frame) {
        quietFrames = isSpeech(frame) ? 0 : quietFrames + 1;
        pause.add(frame);
        if (quietFrames <= FRAMES_AFTER) {
            queue.addAll(pause);
            pause.clear();
        } else if (pause.size() > FRAMES_BEFORE) {
            pause.remove();
        }
    }

    private synchronized void write() throws IOException {
        if (output == null) return;
        // Writing to a full pipe would block this thread, and the smallest ones only fit 4 KB.
        while (!queue.isEmpty() && unread.available() < 6 * FRAME_BYTES) {
            byte[] frame = queue.remove();
            output.write(frame);
            written += frame.length;
            sent.add(frame);
            if (sent.size() > 500) sent.remove();
        }
        if (finished && queue.isEmpty()) {
            output.close();
            output = null;
        }
    }

    /**
     * Whether `frame` is louder than the background noise. In doubt it's speech, because
     * a pause that's passed on only costs a name its capital letter, but speech that isn't is lost.
     */
    private boolean isSpeech(byte[] frame) {
        double all = 0, voices = 0;
        for (int i = 0; i < frame.length; i += 2) {
            int sample = frame[i] & 0xff | frame[i + 1] << 8;
            all += sample * sample;
            // Voices are mostly between 200 and 3000 Hz.
            low += 0.076 * (sample - low);
            voice += 0.692 * (sample - low - voice);
            voices += voice * voice;
        }
        int samples = frame.length / 2;
        if (frames % 2 == 0) {
            // Android's microphones record 90 dB as 2500. Show 40 dB, a quiet room, to 80 dB, a loud voice.
            double decibels = 90 + 10 * Math.log10(all / samples / (2500 * 2500) + 1e-10);
            listener.onMicrophoneLevel((float) Math.max(0, Math.min(1, (decibels - 40) / 40)));
        }
        // The median of 100 ms ignores short clicks.
        frameLevels[frames % frameLevels.length] = 10 * Math.log10(voices / samples + 1);
        double[] sorted = frameLevels.clone();
        Arrays.sort(sorted);
        double level = sorted[sorted.length / 2];
        // The noise is the quietest moment in 2.5 seconds, as even fast speech has short gaps.
        // Microphones can start with nothing at all, which says nothing about the noise.
        if (level > 0) levels[frames % levels.length] = level;
        double noise = Double.MAX_VALUE;
        for (double other : levels) noise = Math.min(noise, other);
        frames++;
        // How loud the user was lately, which fades by 1 dB per second.
        loudest = Math.max(level, loudest - 0.02);
        // It takes a second to get to know the noise. If that isn't at least 22 dB below the user's
        // loud words, it could be louder than their soft ones.
        return frames <= 50 || loudest < noise + 22 || level > Math.max(noise, 11) + 3.5;
    }
}
