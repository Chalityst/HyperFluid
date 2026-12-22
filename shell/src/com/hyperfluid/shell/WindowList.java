package com.hyperfluid.shell;

import android.app.ActivityOptions;
import android.app.TaskStackListener;
import android.content.Context;
import android.content.SharedPreferences;
import android.content.pm.ActivityInfo;
import android.graphics.Rect;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.view.WindowInsets;
import android.view.WindowManager;
import android.view.WindowMetrics;
import android.widget.Toast;
import java.util.ArrayList;
import java.util.List;

/** The open windows, in the order they were opened, and what can be done with them. */
final class WindowList {
    private static final int SETTLE = 60, AGAIN = 600, POLL = 1000; // ms
    private final Context context;
    private final Theme theme;
    private final Runnable changed;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final Runnable update = this::update;
    /** (Focus and visibility settle after the last news, when the animation ends.) */
    private final Runnable again = this::update;
    private final SharedPreferences places;
    private final TaskStackListener listener;
    private final List<Sys.Task> tasks = new ArrayList<>();
    /** What "show desktop" put away, the back one first. */
    private List<Sys.Task> away = new ArrayList<>();
    private boolean homeInFront;
    private int cascade;
    private boolean stopped;

    WindowList(Context c, Runnable changed) {
        context = c;
        theme = Theme.of(c);
        this.changed = changed;
        places = c.getSharedPreferences("windows", 0);
        listener = Sys.listen(this::soon);
        main.post(update);
    }

    void stop() {
        stopped = true;
        main.removeCallbacks(update);
        main.removeCallbacks(again);
        Sys.unlisten(listener);
    }

    /** News comes in bursts: look once. */
    private void soon() {
        if (stopped) return;
        if (!main.hasCallbacks(update)) main.postDelayed(update, SETTLE);
        main.removeCallbacks(again);
        main.postDelayed(again, AGAIN);
    }

    private void update() {
        if (stopped) return;
        main.removeCallbacks(update);
        List<Sys.Task> now = Sys.tasks(context);
        String before = summary();
        List<Sys.Task> kept = new ArrayList<>();
        for (Sys.Task old : tasks) {
            Sys.Task t = find(now, old.id);
            if (t != null) kept.add(t);
        }
        homeInFront = false;
        Rect all = area();
        for (Sys.Task t : now) t.maximized |= t.bounds.equals(all);
        for (int i = now.size() - 1; i >= 0; i--) {
            Sys.Task t = now.get(i);
            if (t.home) homeInFront |= t.visible;
            else if (find(kept, t.id) == null) kept.add(t);
        }
        tasks.clear();
        tasks.addAll(kept);
        for (Sys.Task t : tasks) if (t.visible && !t.maximized) remember(t);
        if (!summary().equals(before)) changed.run();
        if (listener == null) main.postDelayed(update, POLL);
    }

    private String summary() {
        StringBuilder s = new StringBuilder().append(homeInFront);
        for (Sys.Task t : tasks) s.append(' ').append(t.id).append(t.visible).append(t.focused).append(t.maximized);
        return s.toString();
    }

    private static Sys.Task find(List<Sys.Task> list, int id) {
        for (Sys.Task t : list) if (t.id == id) return t;
        return null;
    }

    List<Sys.Task> all() {
        return tasks;
    }

    boolean active(Sys.Task t) {
        return t.visible && t.focused;
    }

    /** Behind home. (Behind a full-screen app it isn't visible either.) */
    boolean minimized(Sys.Task t) {
        return !t.visible && homeInFront;
    }

    /** What a click on its taskbar button does. */
    void toggle(Sys.Task t) {
        if (active(t) && Sys.manages(context)) minimize(t);
        else front(t);
    }

    void front(Sys.Task t) {
        Sys.front(context, t);
        soon();
    }

    void minimize(Sys.Task t) {
        done(Sys.minimize(List.of(t)));
    }

    void close(Sys.Task t) {
        if (!t.maximized) remember(t);
        done(Sys.close(t));
    }

    void maximize(Sys.Task t) {
        if (!t.maximized) remember(t);
        place(t, area()); // (Real full screen needs a transition, which only SystemUI can start.)
    }

    void unmaximize(Sys.Task t) {
        place(t, placeOf(t.component.getPackageName(), false));
    }

    private void place(Sys.Task t, Rect r) {
        if (!t.fullScreen) {
            done(Sys.place(t, r));
            return;
        }
        // Out of sight, changed there, and back: Android then draws it where it is now.
        if (!done(Sys.minimize(List.of(t)))) return;
        main.postDelayed(() -> Sys.window(t, r), 200);
        main.postDelayed(() -> front(t), 400);
    }

    /** To the left or right half of the desktop. */
    void snap(Sys.Task t, boolean left) {
        Rect a = area();
        int g = theme.dp(8), middle = a.centerX();
        place(t, left ? new Rect(a.left + g, a.top + g, middle - g / 2, a.bottom - g) : new Rect(middle + g / 2, a.top + g, a.right - g, a.bottom - g));
    }

    /** All windows away; again brings them back. */
    void showDesktop() {
        update();
        List<Sys.Task> open = new ArrayList<>();
        for (Sys.Task t : Sys.tasks(context)) if (!t.home && t.visible) open.add(0, t);
        if (!open.isEmpty()) {
            if (done(Sys.minimize(open))) away = open;
            return;
        }
        List<Sys.Task> back = new ArrayList<>();
        for (Sys.Task t : away) {
            Sys.Task now = find(tasks, t.id);
            if (now != null) back.add(now);
        }
        if (!back.isEmpty()) done(Sys.restore(back));
    }

    private boolean done(boolean ok) {
        if (!ok) Toast.makeText(context, "Not available: HyperFluidDesktop.apk is missing", Toast.LENGTH_SHORT).show();
        soon();
        return ok;
    }

    /** Opens the app, or brings its window to the front. */
    void open(Apps.App a, boolean fullScreen) {
        for (Sys.Task t : tasks) {
            if (t.component.equals(a.component)) {
                if (fullScreen && !t.maximized) maximize(t);
                else front(t);
                return;
            }
        }
        ActivityOptions o = ActivityOptions.makeBasic();
        if (fullScreen) Sys.fullScreen(o);
        else o.setLaunchBounds(placeOf(a.component.getPackageName(), tall(a)));
        try {
            Apps.get(context).launch(a, null, o.toBundle());
        } catch (RuntimeException e) {
            Log.w("HyperFluid", "can't open " + a.component, e);
            Toast.makeText(context, a.label + " can't be opened", Toast.LENGTH_SHORT).show();
        }
        soon();
    }

    /** For a screen that isn't an app's first. */
    ActivityOptions window(String key) {
        return ActivityOptions.makeBasic().setLaunchBounds(placeOf(key, false));
    }

    /** Made for an upright screen only. */
    private static boolean tall(Apps.App a) {
        switch (a.info.getActivityInfo().screenOrientation) {
            case ActivityInfo.SCREEN_ORIENTATION_PORTRAIT:
            case ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT:
            case ActivityInfo.SCREEN_ORIENTATION_REVERSE_PORTRAIT:
            case ActivityInfo.SCREEN_ORIENTATION_USER_PORTRAIT:
                return true;
            default:
                return false;
        }
    }

    /** What the taskbar and the status bar leave. */
    Rect area() {
        WindowMetrics m = context.getSystemService(WindowManager.class).getMaximumWindowMetrics();
        Rect r = new Rect(m.getBounds());
        r.top += m.getWindowInsets().getInsets(WindowInsets.Type.statusBars()).top;
        r.bottom -= theme.dp(Taskbar.HEIGHT);
        return r;
    }

    private void remember(Sys.Task t) {
        String now = t.bounds.flattenToString(), key = t.component.getPackageName();
        if (!now.equals(places.getString(key, null))) places.edit().putString(key, now).apply();
    }

    /** Where the app was last, or the next place of the cascade. */
    private Rect placeOf(String pkg, boolean tall) {
        Rect a = area(), last = Rect.unflattenFromString(places.getString(pkg, ""));
        // (Some of its caption has to be in reach.)
        if (last != null && last.top >= a.top && last.top < a.bottom - theme.dp(40) && last.right > a.left + theme.dp(120) && last.left < a.right - theme.dp(120)) return last;
        int w = Math.min(a.width(), tall ? theme.dp(411) : Math.max(theme.dp(480), a.width() * 45 / 100));
        int h = Math.min(a.height(), tall ? theme.dp(780) : Math.max(theme.dp(400), a.height() * 60 / 100));
        int x0 = a.left + theme.dp(264), y0 = a.top + theme.dp(56);
        int steps = Math.max(1, Math.min((a.right - x0 - w) / theme.dp(48), (a.bottom - y0 - h) / theme.dp(40)) + 1);
        int i = cascade % steps, turn = cascade / steps % 3;
        cascade++;
        int x = Math.max(a.left, Math.min(x0 + i * theme.dp(48) + turn * theme.dp(160), a.right - w));
        int y = Math.max(a.top, Math.min(y0 + i * theme.dp(40), a.bottom - h));
        return new Rect(x, y, x + w, y + h);
    }
}
