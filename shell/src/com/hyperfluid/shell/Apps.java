package com.hyperfluid.shell;

import android.content.ComponentName;
import android.content.Context;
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
    private List<App> all;

    static synchronized Apps get(Context c) {
        if (instance == null) instance = new Apps(c.getApplicationContext());
        return instance;
    }

    private Apps(Context c) {
        service = c.getSystemService(LauncherApps.class);
        service.registerCallback(this, new Handler(Looper.getMainLooper()));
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

    /** The app that holds this package (the first of its entries), or null. */
    App byPackage(String pkg) {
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

    private void changed() {
        all = null;
        for (Listener l : new ArrayList<>(listeners)) l.onAppsChanged();
    }

    @Override public void onPackageRemoved(String p, UserHandle u) { changed(); }
    @Override public void onPackageAdded(String p, UserHandle u) { changed(); }
    @Override public void onPackageChanged(String p, UserHandle u) { changed(); }
    @Override public void onPackagesAvailable(String[] p, UserHandle u, boolean r) { changed(); }
    @Override public void onPackagesUnavailable(String[] p, UserHandle u, boolean r) { changed(); }
}
