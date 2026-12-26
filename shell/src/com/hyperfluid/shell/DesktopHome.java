package com.hyperfluid.shell;

import android.app.Activity;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.SharedPreferences;
import android.provider.Settings;
import android.util.Log;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.ViewConfiguration;
import android.widget.FrameLayout;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

/** The desktop's home screen: wallpaper, icons, and the taskbar over the windows. */
final class DesktopHome implements HomeActivity.Screen, Apps.Listener {
    private static final String ALL_APPS = "com.hyperfluid.shell.ALL_APPS";
    private static final String FILES = "com.android.documentsui", BROWSER = "org.chromium.webview_shell", GALLERY = "com.android.gallery3d", SETTINGS = "com.android.settings";

    private final Activity activity;
    private final SharedPreferences saved;
    WindowList windows;
    private Theme theme;
    private Taskbar bar;
    private FrameLayout root;
    private Icon selected;
    private boolean startOpen;
    private final BroadcastReceiver meta = new BroadcastReceiver() {
        @Override
        public void onReceive(Context c, Intent i) {
            toggleStart();
        }
    };

    DesktopHome(Activity a) {
        activity = a;
        saved = a.getSharedPreferences("desktop", 0);
        Apps.get(a).listen(this);
        build();
        a.registerReceiver(meta, new IntentFilter(ALL_APPS), Context.RECEIVER_NOT_EXPORTED);
        Sys.allApps(a, PendingIntent.getBroadcast(a, 0, new Intent(ALL_APPS).setPackage(a.getPackageName()).addFlags(Intent.FLAG_RECEIVER_FOREGROUND), PendingIntent.FLAG_IMMUTABLE));
    }

    private void build() {
        theme = Theme.of(activity);
        root = new FrameLayout(activity) {
            @Override
            public boolean onTouchEvent(MotionEvent e) {
                if (e.getActionMasked() == MotionEvent.ACTION_DOWN) select(null);
                return super.onTouchEvent(e);
            }

            @Override
            public boolean showContextMenu(float x, float y) {
                deskMenu(Math.round(x), Math.round(y));
                return true;
            }
        };
        root.setClickable(true);
        root.setLongClickable(true);
        root.setBackground(new Wallpaper(activity, Wallpaper.DESKTOP));
        activity.getWindow().setDecorFitsSystemWindows(false);
        activity.setContentView(root);
        icons();
        windows = new WindowList(activity, () -> bar.refresh());
        bar = new Taskbar(activity, this);
        // Without the means to be above windows it is part of the desktop.
        if (!bar.show(Sys.manages(activity)) && !bar.show(false)) root.addView(bar, new FrameLayout.LayoutParams(-1, theme.dp(Taskbar.HEIGHT), Gravity.BOTTOM));
        bar.refresh();
    }

    private void takeDown() {
        Popup.close();
        windows.stop();
        bar.hide();
    }

    // What is on the desktop and the taskbar.

    private List<Apps.App> saved(String key, String... first) {
        String s = saved.getString(key, null);
        List<Apps.App> apps = new ArrayList<>();
        for (String p : s == null ? Arrays.asList(first) : Arrays.asList(s.split(" "))) {
            Apps.App a = Apps.get(activity).byPackage(p);
            if (a != null) apps.add(a);
        }
        return apps;
    }

    List<Apps.App> pinned() {
        return saved("pinned", FILES, BROWSER, SETTINGS);
    }

    private List<Apps.App> onDesktop() {
        return saved("icons", FILES, BROWSER, GALLERY, SETTINGS);
    }

    /** Adds the app to one of the two, or takes it away. */
    private void flip(String key, List<Apps.App> now, Apps.App a) {
        List<String> names = new ArrayList<>();
        for (Apps.App b : now) names.add(b.component.getPackageName());
        String p = a.component.getPackageName();
        if (!names.remove(p)) names.add(p);
        saved.edit().putString(key, String.join(" ", names)).apply();
        if (key.equals("pinned")) bar.refresh();
        else icons();
    }

    private void icons() {
        for (int i = root.getChildCount() - 1; i >= 0; i--) if (root.getChildAt(i) instanceof Icon) root.removeViewAt(i);
        selected = null;
        int height = activity.getWindowManager().getMaximumWindowMetrics().getBounds().height();
        int rows = Math.max(1, (height - theme.dp(36 + Taskbar.HEIGHT)) / theme.dp(108)), n = 0;
        for (Apps.App a : onDesktop()) {
            FrameLayout.LayoutParams p = new FrameLayout.LayoutParams(theme.dp(96), theme.dp(96));
            p.leftMargin = theme.dp(16) + n / rows * theme.dp(104);
            p.topMargin = theme.dp(36) + n % rows * theme.dp(108);
            root.addView(new Icon(a), p);
            n++;
        }
    }

    private void select(Icon i) {
        if (selected != null) selected.setSelected(false);
        selected = i;
        if (i != null) i.setSelected(true);
    }

    private final class Icon extends Tile {
        private long last, up;

        Icon(Apps.App a) {
            super(activity, DesktopHome.this.theme, true);
            icon(Icons.app(activity, a, theme.dp(52)), 52).label(a.label).shadow();
            ink = theme.onDeep;
            hover = 0x26ffffff;
            selected = 0x40ffffff;
            radius = theme.dp(18);
            click(() -> {
                long now = up; // (of the press itself: a busy app gets it late)
                boolean twice = now - last < ViewConfiguration.getDoubleTapTimeout() + 200;
                last = twice ? 0 : now;
                select(this);
                if (twice) windows.open(a, false);
            });
            menu = (x, y) -> {
                select(this);
                appMenu(a, x, y);
            };
        }

        @Override
        public boolean onTouchEvent(MotionEvent e) {
            if (e.getActionMasked() == MotionEvent.ACTION_UP) up = e.getEventTime();
            return super.onTouchEvent(e);
        }
    }

    /** The window's name in menus. */
    String name(Sys.Task t) {
        Apps.App a = Apps.get(activity).byPackage(t.component.getPackageName());
        return a != null ? a.label : t.component.getPackageName();
    }

    // Menus.

    void toggleStart() {
        if (startOpen) {
            Popup.close();
            return;
        }
        startOpen = true;
        new StartPanel(activity, this).show(() -> {
            startOpen = false;
            bar.startOpen(false);
        });
        bar.startOpen(startOpen);
    }

    /** Ask before what ends every app. */
    void sure(int icon, String label, Runnable r) {
        new ContextMenu(activity).add(icon, label, r).add(R.drawable.ic_close, "Cancel", () -> {}).show(theme.dp(8), Integer.MAX_VALUE / 2);
    }

    /** The open windows by name. */
    void windowMenu() {
        ContextMenu m = new ContextMenu(activity);
        for (Sys.Task t : windows.all()) {
            Apps.App a = Apps.get(activity).byPackage(t.component.getPackageName());
            m.add(a != null ? Icons.app(activity, a, theme.dp(28)) : Icons.line(activity, R.drawable.ic_maximize, theme.ink, 0), 28, name(t), () -> windows.front(t));
        }
        if (windows.all().isEmpty()) m.add(R.drawable.ic_windows, "No open windows", null);
        else m.line().add(R.drawable.ic_desktop, "Show desktop", windows::showDesktop);
        m.show(theme.dp(96), Integer.MAX_VALUE / 2);
    }

    private void deskMenu(int x, int y) {
        Apps.App files = Apps.get(activity).byPackage(FILES);
        ContextMenu m = new ContextMenu(activity).add(R.drawable.ic_grid, "Apps", this::toggleStart);
        if (files != null) m.add(R.drawable.ic_folder, "Open " + files.label, () -> windows.open(files, false));
        m.line().add(theme.dark ? R.drawable.ic_sun : R.drawable.ic_moon, theme.dark ? "Use light theme" : "Use dark theme", () -> Sys.dark(activity, !theme.dark))
            .add(R.drawable.ic_sliders, "Display settings", () -> start(Settings.ACTION_DISPLAY_SETTINGS))
            .add(R.drawable.ic_desktop, "Show desktop", windows::showDesktop).show(x, y);
    }

    void taskMenu(Sys.Task t, Apps.App a, int x) {
        ContextMenu m = new ContextMenu(activity);
        boolean can = Sys.manages(activity);
        if (can) {
            m.add(R.drawable.ic_snap_left, "Snap left", () -> windows.snap(t, true)).add(R.drawable.ic_snap_right, "Snap right", () -> windows.snap(t, false));
            if (t.maximized) m.add(R.drawable.ic_restore, "Restore", () -> windows.unmaximize(t));
            else m.add(R.drawable.ic_maximize, "Maximise", () -> windows.maximize(t));
            m.add(R.drawable.ic_minimize, "Minimise", windows.minimized(t) ? null : () -> windows.minimize(t)).line();
        } else {
            m.add(R.drawable.ic_maximize, "Bring to front", () -> windows.front(t));
        }
        if (a != null) pin(m, a);
        if (can) m.add(R.drawable.ic_close, "Close", () -> windows.close(t));
        m.show(x, Integer.MAX_VALUE / 2);
    }

    void pinMenu(Apps.App a, int x) {
        ContextMenu m = new ContextMenu(activity).add(R.drawable.ic_maximize, "Open", () -> windows.open(a, false));
        pin(m, a);
        m.show(x, Integer.MAX_VALUE / 2);
    }

    private void pin(ContextMenu m, Apps.App a) {
        m.add(R.drawable.ic_pin, has(pinned(), a) ? "Unpin from taskbar" : "Pin to taskbar", () -> flip("pinned", pinned(), a));
    }

    void appMenu(Apps.App a, int x, int y) {
        ContextMenu m = new ContextMenu(activity).add(R.drawable.ic_restore, "Open", () -> windows.open(a, false)).add(R.drawable.ic_maximize, "Open full screen", () -> windows.open(a, true)).line();
        pin(m, a);
        m.add(R.drawable.ic_desktop, has(onDesktop(), a) ? "Remove from desktop" : "Add to desktop", () -> flip("icons", onDesktop(), a))
            .add(R.drawable.ic_sliders, "App info", () -> Apps.get(activity).details(a, null)).show(x, y);
    }

    private static boolean has(List<Apps.App> list, Apps.App a) {
        for (Apps.App b : list) if (b.component.getPackageName().equals(a.component.getPackageName())) return true;
        return false;
    }

    void settings() {
        Apps.App a = Apps.get(activity).byPackage(SETTINGS);
        if (a != null) windows.open(a, false);
        else start(Settings.ACTION_SETTINGS);
    }

    private void start(String action) {
        try {
            activity.startActivity(new Intent(action).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK), windows.window(action).toBundle());
        } catch (RuntimeException e) {
            Log.w("HyperFluid", "can't open " + action, e);
        }
    }

    @Override
    public void onAppsChanged() {
        icons();
        bar.refresh();
    }

    @Override
    public void onNewIntent() {
        Popup.close();
    }

    @Override
    public void onConfigurationChanged() {
        takeDown();
        build();
    }

    @Override
    public boolean onBack() {
        return false;
    }

    @Override
    public void onDestroy() {
        Sys.allApps(activity, null);
        activity.unregisterReceiver(meta);
        Apps.get(activity).unlisten(this);
        takeDown();
    }
}
