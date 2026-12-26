package com.hyperfluid.shell;

import android.app.AlarmManager;
import android.content.ContentResolver;
import android.content.ContentValues;
import android.content.Context;
import android.net.Uri;
import android.os.Environment;
import android.os.Handler;
import android.os.Looper;
import android.provider.MediaStore;
import android.util.Log;
import android.webkit.MimeTypeMap;
import android.widget.Toast;
import java.io.BufferedOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.EOFException;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Locale;

/**
 * Files from and to the PC. HyperFluid listens at the gateway of the phone's
 * network (crates/hf-core/src/linuxvm/share.rs has the words they use) and
 * knows this app by a secret that ordinary apps can't read.
 */
final class Pc {
    private static final String TAG = "HyperFluid";
    private static final Path SECRET = Path.of("/product/etc/hyperfluid/pc");
    private static boolean started;

    private Pc() {}

    /** Is there a PC that takes files? */
    static boolean there() {
        return Files.isReadable(SECRET);
    }

    /** Take files from now on. */
    static synchronized void start(Context c) {
        if (started || !there()) return;
        started = true;
        Context app = c.getApplicationContext();
        Thread t = new Thread(() -> {
            while (true) {
                try (Socket s = call('W')) {
                    DataInputStream in = new DataInputStream(s.getInputStream());
                    while (true) s.getOutputStream().write(take(app, in));
                } catch (IOException e) {
                    Log.i(TAG, "no line to the PC: " + e);
                }
                try {
                    Thread.sleep(3000);
                } catch (InterruptedException e) {
                    return;
                }
            }
        }, "pc");
        t.setDaemon(true);
        t.start();
    }

    private static Socket call(char what) throws IOException {
        Socket s = new Socket();
        try {
            s.connect(new InetSocketAddress("10.0.2.2", 4010), 5000);
            s.getOutputStream().write((Files.readString(SECRET).trim() + what).getBytes(StandardCharsets.US_ASCII));
            return s;
        } catch (IOException | RuntimeException e) {
            s.close();
            throw e;
        }
    }

    /** The phone stood still for a while: set its clock. */
    private static boolean clock(Context c, long now) {
        try {
            c.getSystemService(AlarmManager.class).setTime(now);
            return true;
        } catch (RuntimeException e) {
            Log.w(TAG, "can't set the clock", e);
            return false;
        }
    }

    /** One file into Downloads: what to answer (share.rs). */
    private static int take(Context c, DataInputStream in) throws IOException {
        String name = in.readUTF();
        long left = in.readLong();
        if (name.isEmpty()) return clock(c, left) ? 1 : 0;
        int dot = name.lastIndexOf('.');
        String type = dot < 0 ? null : MimeTypeMap.getSingleton().getMimeTypeFromExtension(name.substring(dot + 1).toLowerCase(Locale.ROOT));
        ContentResolver all = c.getContentResolver();
        ContentValues v = new ContentValues();
        v.put(MediaStore.MediaColumns.DISPLAY_NAME, name);
        v.put(MediaStore.MediaColumns.MIME_TYPE, type != null ? type : "application/octet-stream");
        v.put(MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS);
        v.put(MediaStore.MediaColumns.IS_PENDING, 1);
        Uri uri = null;
        OutputStream out = null;
        try {
            uri = all.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, v);
            if (uri != null) out = all.openOutputStream(uri);
        } catch (IOException | RuntimeException e) {
            Log.w(TAG, "can't keep a file", e);
        }
        boolean whole = false;
        try {
            byte[] b = new byte[1 << 17];
            while (left > 0) {
                int n = in.read(b, 0, (int) Math.min(b.length, left));
                if (n < 0) throw new EOFException();
                left -= n;
                if (out == null) continue;
                try {
                    out.write(b, 0, n);
                } catch (IOException e) {
                    // (No room: the rest still comes, and is dropped.)
                    Log.w(TAG, "can't keep a file", e);
                    out.close();
                    out = null;
                }
            }
            if (out != null) {
                out.close();
                v.clear();
                v.put(MediaStore.MediaColumns.IS_PENDING, 0);
                all.update(uri, v, null, null);
                whole = true;
            }
        } finally {
            if (!whole && uri != null) all.delete(uri, null, null);
        }
        if (!whole) return 0;
        String said = name + " is in Downloads";
        int answer = 1;
        if (Install.isApp(name)) {
            // Whoever sent it wants it there.
            String problem = Install.now(c, uri);
            answer = problem == null ? 2 : 3;
            said = problem == null ? "Installed" : "Not installed: " + problem;
        }
        String line = said;
        new Handler(Looper.getMainLooper()).post(() -> Toast.makeText(c, line, Toast.LENGTH_LONG).show());
        return answer;
    }

    /** Start again as a desktop, or a desktop as a phone. */
    static void otherMode(Context c) {
        ask(c, 'M');
    }

    static void powerOff(Context c) {
        ask(c, 'P');
    }

    /** HyperFluid does it, as if asked in its window: Android's files are safe. */
    private static void ask(Context c, char what) {
        Context app = c.getApplicationContext();
        new Thread(() -> {
            try (Socket s = call(what)) {
                if (s.getInputStream().read() == 1) return;
            } catch (IOException | RuntimeException e) {
                Log.w(TAG, "the PC doesn't answer", e);
            }
            new Handler(Looper.getMainLooper()).post(() -> Toast.makeText(app, "That didn't work. Use the menu of HyperFluid's window.", Toast.LENGTH_LONG).show());
        }, "ask").start();
    }

    /** Give the PC a file. */
    static void give(String name, InputStream from) throws IOException {
        try (from; Socket s = call('S')) {
            s.setSoTimeout(60_000);
            DataOutputStream out = new DataOutputStream(new BufferedOutputStream(s.getOutputStream(), 1 << 16));
            byte[] b = name.getBytes(StandardCharsets.UTF_8);
            if (b.length > 1000) b = "File".getBytes(StandardCharsets.UTF_8);
            out.writeShort(b.length);
            out.write(b);
            byte[] part = new byte[1 << 16];
            for (int n; (n = from.read(part)) >= 0; ) {
                if (n == 0) continue;
                out.writeInt(n);
                out.write(part, 0, n);
            }
            out.writeInt(0);
            out.flush();
            if (s.getInputStream().read() != 1) throw new IOException("the PC did not keep it");
        }
    }
}
