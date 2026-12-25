package com.hyperfluid.shell;

import android.content.BroadcastReceiver;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.LauncherActivityInfo;
import android.content.pm.LauncherApps;
import android.graphics.Rect;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.Process;
import android.os.UserHandle;
import java.text.Collator;
import java.text.Normalizer;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.Objects;

/** The installed apps, by name, kept up to date. */
final class Apps extends LauncherApps.Callback {
    static final class App {
        final LauncherActivityInfo info;
        final ComponentName component;
        final String label;
        private final String folded;

        App(LauncherActivityInfo i) {
            info = i;
            component = i.getComponentName();
            label = i.getLabel().toString();
            folded = fold(label);
        }
    }

    interface Listener {
        void onAppsChanged();
    }

    private static Apps instance;
    private final LauncherApps service;
    private final List<Listener> listeners = new ArrayList<>();
    private final Runnable tell = this::tell;
    private List<App> all;

    static synchronized Apps get(Context c) {
        if (instance == null) instance = new Apps(c.getApplicationContext());
        return instance;
    }

    private Apps(Context c) {
        service = c.getSystemService(LauncherApps.class);
        service.registerCallback(this, new Handler(Looper.getMainLooper()));
        // Until then Android lists only the few apps that run without the user's storage.
        c.registerReceiver(new BroadcastReceiver() {
            @Override
            public void onReceive(Context c, Intent i) {
                changed();
            }
        }, new IntentFilter(Intent.ACTION_USER_UNLOCKED));
    }

    /** All of them, sorted by name. */
    List<App> all() {
        if (all == null) {
            all = new ArrayList<>();
            for (LauncherActivityInfo i : service.getActivityList(null, Process.myUserHandle())) {
                all.add(new App(i));
            }
            Collator by = Collator.getInstance();
            all.sort((a, b) -> by.compare(a.label, b.label));
        }
        return all;
    }

    /** Google's app for the same job as one of plain Android's, or null. */
    private static String googles(String pkg) {
        switch (pkg) {
            case "com.android.dialer": return "com.google.android.dialer";
            case "com.android.messaging": return "com.google.android.apps.messaging";
            case "org.chromium.webview_shell": return "com.android.chrome";
            case "com.android.documentsui": return "com.google.android.documentsui";
            case "com.android.calendar": return "com.google.android.calendar";
            case "com.android.deskclock": return "com.google.android.deskclock";
            case "com.android.contacts": return "com.google.android.contacts";
            case "com.android.gallery3d": return "com.google.android.apps.photos";
            case "com.android.music": return "com.google.android.apps.youtube.music";
            default: return null;
        }
    }

    /** The app that holds this package, else Google's app for the same job, or null. */
    App byPackage(String pkg) {
        App a = entry(pkg);
        String other = a == null ? googles(pkg) : null;
        return other == null ? a : entry(other);
    }

    /** The package's first entry, or null. */
    private App entry(String pkg) {
        for (App a : all()) {
            if (a.component.getPackageName().equals(pkg)) return a;
        }
        return null;
    }

    /** Matches: the name's start first, then a word's start, then anywhere. */
    List<App> search(String text) {
        String q = fold(text.trim());
        List<App> start = new ArrayList<>(), word = new ArrayList<>(), any = new ArrayList<>();
        for (App a : all()) {
            if (a.folded.startsWith(q)) start.add(a);
            else if (a.folded.contains(" " + q)) word.add(a);
            else if (a.folded.contains(q)) any.add(a);
        }
        start.addAll(word);
        start.addAll(any);
        return start;
    }

    void launch(App a, Rect from, Bundle options) {
        service.startMainActivity(a.component, Process.myUserHandle(), from, options);
    }

    void details(App a, Rect from) {
        service.startAppDetailsActivity(a.component, Process.myUserHandle(), from, null);
    }

    void listen(Listener l) {
        listeners.add(l);
    }

    void unlisten(Listener l) {
        listeners.remove(l);
    }

    private static String fold(String s) {
        return Normalizer.normalize(s, Normalizer.Form.NFD).replaceAll("\\p{M}", "").toLowerCase(Locale.ROOT);
    }

    /** Android says so often, mostly of apps without a place in the list. */
    private void changed() {
        Finger.whenUp(tell);
    }

    private void tell() {
        List<App> old = all;
        all = null;
        if (old != null && same(old, all())) {
            all = old;
            return;
        }
        for (Listener l : new ArrayList<>(listeners)) l.onAppsChanged();
    }

    /** (An app that was updated is in another folder.) */
    private static boolean same(List<App> a, List<App> b) {
        if (a.size() != b.size()) return false;
        for (int i = 0; i < a.size(); i++) {
            App x = a.get(i), y = b.get(i);
            if (!x.component.equals(y.component) || !x.label.equals(y.label)
                || !Objects.equals(x.info.getApplicationInfo().sourceDir, y.info.getApplicationInfo().sourceDir)) return false;
        }
        return true;
    }

    @Override public void onPackageRemoved(String p, UserHandle u) { changed(); }
    @Override public void onPackageAdded(String p, UserHandle u) { changed(); }
    @Override public void onPackageChanged(String p, UserHandle u) { changed(); }
    @Override public void onPackagesAvailable(String[] p, UserHandle u, boolean r) { changed(); }
    @Override public void onPackagesUnavailable(String[] p, UserHandle u, boolean r) { changed(); }
}
