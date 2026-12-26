package com.hyperfluid.shell;

import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.PackageInstaller;
import android.net.Uri;
import android.os.Build;
import android.util.Log;
import java.io.BufferedInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.TimeUnit;
import java.util.zip.ZipEntry;
import java.util.zip.ZipInputStream;

/** Installs apps that the user dropped on HyperFluid's window: one file, or several in an archive. */
final class Install {
    private static final String TAG = "HyperFluid";
    private static final String DONE = "com.hyperfluid.shell.INSTALLED";
    /** What a part made for one kind of processor has in its name. */
    private static final String[] KINDS = {"arm64_v8a", "armeabi_v7a", "armeabi", "x86_64", "x86"};

    private Install() {}

    /** (share.rs has the same list.) */
    static boolean isApp(String name) {
        String n = name.toLowerCase(Locale.ROOT);
        return n.endsWith(".apk") || n.endsWith(".apks") || n.endsWith(".xapk") || n.endsWith(".apkm");
    }

    /** Null if it went well, else what the matter is. */
    static String now(Context c, Uri file) {
        PackageInstaller all = c.getPackageManager().getPackageInstaller();
        int id = -1;
        try {
            List<String> parts = parts(c, file);
            id = all.createSession(new PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL));
            try (PackageInstaller.Session s = all.openSession(id)) {
                if (parts.isEmpty()) {
                    try (InputStream in = open(c, file)) {
                        put(s, "base", in);
                    }
                } else {
                    int n = 0;
                    try (ZipInputStream zip = new ZipInputStream(open(c, file))) {
                        for (ZipEntry e; (e = zip.getNextEntry()) != null; ) {
                            if (parts.contains(e.getName())) put(s, "part" + n++, zip);
                        }
                    }
                }
                return commit(c, s, id);
            }
        } catch (IOException | RuntimeException e) {
            Log.w(TAG, "can't install", e);
            if (id >= 0) {
                try {
                    all.abandonSession(id);
                } catch (RuntimeException gone) {
                    // (It ended by itself.)
                }
            }
            return "the file can't be read";
        }
    }

    private static InputStream open(Context c, Uri file) throws IOException {
        InputStream in = c.getContentResolver().openInputStream(file);
        if (in == null) throw new IOException("no file");
        return new BufferedInputStream(in, 1 << 17);
    }

    /** The app's parts in an archive; none: the file is the app itself. */
    private static List<String> parts(Context c, Uri file) throws IOException {
        List<String> parts = new ArrayList<>();
        try (ZipInputStream zip = new ZipInputStream(open(c, file))) {
            for (ZipEntry e; (e = zip.getNextEntry()) != null; ) {
                String n = e.getName().toLowerCase(Locale.ROOT);
                if (n.equals("androidmanifest.xml")) return List.of();
                // (An .apks file can have the whole app once more, for old phones.)
                if (n.endsWith(".apk") && !n.startsWith("standalones/") && fits(n)) parts.add(e.getName());
            }
        }
        if (parts.isEmpty()) throw new IOException("no app in it");
        return parts;
    }

    /** Is it not for another kind of processor? */
    private static boolean fits(String name) {
        for (String kind : KINDS) {
            if (!name.contains("config." + kind) && !name.contains("-" + kind)) continue;
            for (String ours : Build.SUPPORTED_ABIS) {
                if (ours.replace('-', '_').equals(kind)) return true;
            }
            return false;
        }
        return true;
    }

    private static void put(PackageInstaller.Session s, String name, InputStream in) throws IOException {
        try (OutputStream out = s.openWrite(name + ".apk", 0, -1)) {
            byte[] b = new byte[1 << 17];
            for (int n; (n = in.read(b)) >= 0; ) out.write(b, 0, n);
            s.fsync(out);
        }
    }

    private static String commit(Context c, PackageInstaller.Session s, int id) {
        BlockingQueue<String> answer = new ArrayBlockingQueue<>(4);
        String action = DONE + id;
        BroadcastReceiver r = new BroadcastReceiver() {
            @Override
            public void onReceive(Context c, Intent i) {
                int how = i.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE);
                if (how == PackageInstaller.STATUS_PENDING_USER_ACTION) {
                    // Android wants to ask first.
                    Intent ask = i.getParcelableExtra(Intent.EXTRA_INTENT, Intent.class);
                    if (ask != null) c.startActivity(ask.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
                } else {
                    answer.offer(how == PackageInstaller.STATUS_SUCCESS ? "" : why(how, i.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE)));
                }
            }
        };
        c.registerReceiver(r, new IntentFilter(action), Context.RECEIVER_NOT_EXPORTED);
        try {
            s.commit(PendingIntent.getBroadcast(c, id, new Intent(action).setPackage(c.getPackageName()), PendingIntent.FLAG_MUTABLE | PendingIntent.FLAG_UPDATE_CURRENT).getIntentSender());
            String a = answer.poll(300, TimeUnit.SECONDS);
            return a == null ? "it takes too long" : a.isEmpty() ? null : a;
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            return "it was stopped";
        } finally {
            c.unregisterReceiver(r);
        }
    }

    private static String why(int how, String more) {
        Log.w(TAG, "not installed: " + how + " " + more);
        String m = more == null ? "" : more;
        if (m.contains("NO_MATCHING_ABIS")) return "it is only for another kind of processor";
        if (m.contains("DOWNGRADE")) return "a newer version is there already";
        if (m.contains("MISSING_SPLIT")) return "it is only a part of the app";
        switch (how) {
            case PackageInstaller.STATUS_FAILURE_STORAGE: return "there is too little room";
            case PackageInstaller.STATUS_FAILURE_CONFLICT: return "the app that is there is signed by someone else";
            case PackageInstaller.STATUS_FAILURE_INCOMPATIBLE: return "it doesn't fit this Android";
            case PackageInstaller.STATUS_FAILURE_INVALID: return "the file is damaged or not signed";
            case PackageInstaller.STATUS_FAILURE_ABORTED: return "it was cancelled";
            default: return "Android refused it";
        }
    }
}
