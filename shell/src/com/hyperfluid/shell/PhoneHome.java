package com.hyperfluid.shell;

import android.app.Activity;
import android.content.ActivityNotFoundException;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.ActivityInfo;
import android.content.pm.LauncherApps;
import android.content.pm.ShortcutInfo;
import android.content.res.Configuration;
import android.graphics.Insets;
import android.graphics.Rect;
import android.os.Process;
import android.provider.Settings;
import android.view.KeyEvent;
import android.view.View;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.animation.PathInterpolator;
import android.widget.FrameLayout;
import android.widget.Toast;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;

/** The phone's home screen: the surface with its apps, and all apps over it. */
final class PhoneHome implements HomeActivity.Screen, HomeSurface.Host, Drawer.Host, Apps.Listener {
    /** Not an app: the way to desktop mode. */
    private static final String DESKTOP = "desktop";
    private static final String[] DOCK = {"com.android.dialer", "com.android.messaging", "org.chromium.webview_shell", "com.android.camera2"};
    private static final String[] GRID = {"com.android.settings", "com.android.documentsui", "com.android.calendar", "com.android.deskclock",
        "com.android.gallery3d", "com.android.vending", "com.google.android.youtube", DESKTOP, "com.android.contacts", "com.android.music",
        "com.google.android.gm", "com.google.android.apps.maps"};
    /** What can change without anything here looking different. */
    private static final int KEYS = ActivityInfo.CONFIG_KEYBOARD | ActivityInfo.CONFIG_KEYBOARD_HIDDEN | ActivityInfo.CONFIG_NAVIGATION;

    private final Activity a;
    private final Apps apps;
    private final SharedPreferences saved;
    private Configuration now;
    private Theme t;
    private FrameLayout root;
    private HomeSurface home;
    private Drawer drawer;
    private Menu menu;
    private boolean open;

    PhoneHome(Activity a) {
        this.a = a;
        apps = Apps.get(a);
        saved = a.getSharedPreferences("phone", 0);
        a.getWindow().setDecorFitsSystemWindows(false);
        build();
        apps.listen(this);
    }

    private void build() {
        now = new Configuration(a.getResources().getConfiguration());
        t = Theme.of(a);
        root = new FrameLayout(a);
        home = new HomeSurface(a, t, this);
        home.setGlanceClicks(v -> openPackage("com.android.calendar"), v -> openPackage("com.android.deskclock"));
        drawer = new Drawer(a, t, this);
        drawer.setVisibility(View.GONE);
        root.addView(home);
        root.addView(drawer);
        root.setOnApplyWindowInsetsListener((v, i) -> {
            Insets bars = i.getInsets(WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout());
            home.setBars(bars);
            drawer.setInsets(bars, i.getInsets(WindowInsets.Type.ime()).bottom);
            return WindowInsets.CONSUMED;
        });
        fillHome();
        a.setContentView(root);
        barColors();
    }

    /** Light icons in Android's bars, but dark ones over light frosted glass. */
    private void barColors() {
        int status = WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS, nav = WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS;
        WindowInsetsController w = a.getWindow().getInsetsController();
        if (w != null) w.setSystemBarsAppearance(open && !t.dark ? status | nav : 0, status | nav);
    }

    // The apps on the home screen

    private List<String> placed() {
        String s = saved.getString("grid", null);
        List<String> l = new ArrayList<>(s == null ? Arrays.asList(GRID) : s.isEmpty() ? Collections.emptyList() : Arrays.asList(s.split("\n")));
        l.replaceAll(this::installed);
        return l;
    }

    /** The package that stands in for this one here, if another does. */
    private String installed(String pkg) {
        Apps.App app = apps.byPackage(pkg);
        return app == null ? pkg : app.component.getPackageName();
    }

    private void place(List<String> grid) {
        saved.edit().putString("grid", String.join("\n", grid)).apply();
        fillHome();
    }

    private void fillHome() {
        List<AppCell> grid = new ArrayList<>(), dock = new ArrayList<>();
        for (String p : placed()) {
            Apps.App app = apps.byPackage(p);
            if (app != null) grid.add(cell(app, AppCell.Kind.GRID));
            else if (p.equals(DESKTOP)) grid.add(desktop());
        }
        for (String p : DOCK) {
            Apps.App app = apps.byPackage(p);
            if (app != null) dock.add(cell(app, AppCell.Kind.DOCK));
        }
        home.setApps(grid, dock);
    }

    private AppCell cell(Apps.App app, AppCell.Kind kind) {
        AppCell c = new AppCell(a, t, kind, home.iconSize(), t.onDeep);
        c.show(Icons.app(a, app, home.iconSize()), app.label);
        c.setOnClickListener(v -> open(app, c));
        c.setOnLongClickListener(v -> menu(app, c));
        return c;
    }

    private AppCell desktop() {
        AppCell c = new AppCell(a, t, AppCell.Kind.GRID, home.iconSize(), t.onDeep);
        c.show(Icons.sized(a, R.drawable.app_desktop, home.iconSize()), "Desktop");
        c.setOnClickListener(v -> {
            Rect at = new Rect();
            c.getGlobalVisibleRect(at);
            desktopMode(at);
        });
        c.setOnLongClickListener(v -> show(new Menu(a, t, "Desktop").add(R.drawable.ic_close, "Remove from home", () -> remove(DESKTOP)), c));
        return c;
    }

    private void remove(String what) {
        List<String> l = placed();
        l.remove(what);
        place(l);
    }

    /** Android learns its mode when it starts, so this restarts it. */
    private void desktopMode(Rect at) {
        if (!Pc.there()) say("Desktop mode: close HyperFluid and start it with HF_MODE=desktop");
        else show(new Menu(a, t, "Desktop mode").add(R.drawable.ic_desktop, "Restart as a desktop", () -> Pc.otherMode(a)).add(R.drawable.ic_close, "Cancel", () -> {}), at);
    }

    private void say(String s) {
        Toast.makeText(a, s, Toast.LENGTH_LONG).show();
    }

    @Override
    public void onAppsChanged() {
        fillHome();
        drawer.refresh();
    }

    // Opening things

    @Override
    public void open(Apps.App app, AppCell from) {
        try {
            apps.launch(app, from == null ? null : from.iconOnScreen(), null);
        } catch (ActivityNotFoundException | SecurityException | IllegalStateException e) {
            say(app.label + " can't be opened");
        }
    }

    private void openPackage(String pkg) {
        Apps.App app = apps.byPackage(pkg);
        if (app != null) open(app, null);
    }

    @Override
    public boolean menu(Apps.App app, AppCell from) {
        Menu m = new Menu(a, t, app.label);
        shortcuts(m, app);
        m.add(R.drawable.ic_sliders, "App info", () -> apps.details(app, from.iconOnScreen()));
        String pkg = app.component.getPackageName();
        List<String> on = placed();
        if (on.contains(pkg)) {
            m.add(R.drawable.ic_close, "Remove from home", () -> remove(pkg));
        } else if (Arrays.stream(DOCK).map(this::installed).noneMatch(pkg::equals) && on.size() < home.room()) {
            m.add(R.drawable.ic_home, "Add to home", () -> {
                on.add(pkg);
                place(on);
            });
        }
        show(m, from);
        return true;
    }

    /** The app's own first four shortcuts. */
    private void shortcuts(Menu m, Apps.App app) {
        LauncherApps l = a.getSystemService(LauncherApps.class);
        List<ShortcutInfo> all;
        try {
            all = !l.hasShortcutHostPermission() ? null : l.getShortcuts(new LauncherApps.ShortcutQuery().setActivity(app.component)
                .setPackage(app.component.getPackageName())
                .setQueryFlags(LauncherApps.ShortcutQuery.FLAG_MATCH_DYNAMIC | LauncherApps.ShortcutQuery.FLAG_MATCH_MANIFEST), Process.myUserHandle());
        } catch (SecurityException | IllegalStateException e) {
            all = null; // (not the home app at the moment)
        }
        if (all == null || all.isEmpty()) return;
        all = new ArrayList<>(all);
        all.sort((x, y) -> x.isDeclaredInManifest() != y.isDeclaredInManifest() ? (x.isDeclaredInManifest() ? -1 : 1) : x.getRank() - y.getRank());
        for (ShortcutInfo s : all.subList(0, Math.min(4, all.size()))) {
            m.add(l.getShortcutIconDrawable(s, a.getResources().getDisplayMetrics().densityDpi), String.valueOf(s.getShortLabel()), () -> {
                try {
                    l.startShortcut(s, null, null);
                } catch (ActivityNotFoundException | SecurityException | IllegalStateException e) {
                    say(s.getShortLabel() + " can't be opened");
                }
            });
        }
        m.line();
    }

    private boolean show(Menu m, AppCell from) {
        // (The finger is still down: its next moves are not a swipe.)
        from.getParent().requestDisallowInterceptTouchEvent(true);
        return show(m, from.iconOnScreen());
    }

    private boolean show(Menu m, Rect at) {
        closeMenu();
        menu = m;
        m.show(root, at);
        return true;
    }

    private void closeMenu() {
        if (menu != null) menu.close();
        menu = null;
    }

    @Override
    public void surfaceMenu(float x, float y) {
        Rect at = new Rect((int) x, (int) y, (int) x, (int) y);
        Menu m = new Menu(a, t, "Home screen").add(R.drawable.ic_grid, "All apps", this::openDrawer)
            // (Only an app signed with Android's key may switch the theme itself.)
            .add(R.drawable.ic_moon, "Display and theme", () -> a.startActivity(new Intent(Settings.ACTION_DISPLAY_SETTINGS)))
            .add(R.drawable.ic_sliders, "Settings", () -> a.startActivity(new Intent(Settings.ACTION_SETTINGS)))
            .add(R.drawable.ic_desktop, "Desktop mode", () -> desktopMode(at));
        show(m, at);
    }

    /** Android's own, until HyperFluid has one. */
    @Override
    public void openPanel() {
        try {
            Object bar = a.getSystemService("statusbar");
            bar.getClass().getMethod("expandNotificationsPanel").invoke(bar);
        } catch (ReflectiveOperationException | RuntimeException e) {
            android.util.Log.w("HyperFluidShell", "no notification panel", e);
        }
    }

    // All apps

    @Override
    public void openDrawer() {
        openDrawer("", false);
    }

    @Override
    public void openSearch() {
        openDrawer("", true);
    }

    private void openDrawer(String query, boolean typing) {
        if (open) return;
        open = true;
        drawer.setQuery(query);
        drawer.setPosition(0);
        drawer.setVisibility(View.VISIBLE);
        drawer.focus(typing);
        drawer.setAlpha(0);
        drawer.setTranslationY(t.dp(24));
        View under = home;
        drawer.animate().alpha(1).translationY(0).setDuration(200).setInterpolator(new PathInterpolator(.2f, 0, 0, 1)).withLayer()
            .withEndAction(() -> {
                if (open) under.setVisibility(View.INVISIBLE); // (or it would be painted below every frame)
            });
        barColors();
    }

    @Override
    public void closeDrawer() {
        closeDrawer(true);
    }

    private void closeDrawer(boolean slowly) {
        if (!open) return;
        open = false;
        home.setVisibility(View.VISIBLE);
        drawer.leave();
        drawer.animate().cancel();
        Drawer d = drawer;
        Runnable gone = () -> {
            if (open) return;
            d.setVisibility(View.GONE);
            d.setQuery("");
        };
        if (slowly) d.animate().alpha(0).setDuration(100).withLayer().withEndAction(gone);
        else gone.run();
        barColors();
    }

    // What the activity tells

    @Override
    public void onNewIntent() {
        closeMenu();
        closeDrawer(a.hasWindowFocus());
    }

    @Override
    public void onStop() {
        closeMenu();
        closeDrawer(false);
    }

    @Override
    public void onConfigurationChanged() {
        Configuration next = a.getResources().getConfiguration();
        if ((now.diff(next) & ~KEYS) == 0) return;
        closeMenu();
        String query = drawer.query();
        boolean typing = drawer.typing();
        int at = drawer.position();
        drawer.animate().cancel();
        build();
        if (!open) return;
        home.setVisibility(View.INVISIBLE);
        drawer.setVisibility(View.VISIBLE);
        drawer.setQuery(query);
        drawer.setPosition(at);
        if (typing) drawer.focus(true);
    }

    @Override
    public boolean onBack() {
        if (!open) return false;
        if (!drawer.query().isEmpty()) drawer.setQuery("");
        else closeDrawer(true);
        return true;
    }

    /** Typing searches from anywhere here. */
    @Override
    public boolean onKey(KeyEvent e) {
        int key = e.getKeyCode();
        if (key == KeyEvent.KEYCODE_ESCAPE) {
            if (e.getAction() == KeyEvent.ACTION_DOWN && e.getRepeatCount() == 0) onBack();
            return true;
        }
        if (e.getAction() != KeyEvent.ACTION_DOWN) return false;
        if (open && drawer.typing()) {
            return (key == KeyEvent.KEYCODE_ENTER || key == KeyEvent.KEYCODE_NUMPAD_ENTER) && (e.getRepeatCount() > 0 || drawer.openFirst());
        }
        int c = e.getUnicodeChar();
        if (c <= ' ' || e.isCtrlPressed() || e.isAltPressed() || e.isMetaPressed()) return false;
        if (open) {
            drawer.focus(true);
            return false; // (now the field gets it)
        }
        openDrawer(new String(Character.toChars(c)), true);
        return true;
    }

    @Override
    public void onDestroy() {
        closeMenu();
        apps.unlisten(this);
    }
}
