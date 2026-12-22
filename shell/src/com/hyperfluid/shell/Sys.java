package com.hyperfluid.shell;

import android.accessibilityservice.AccessibilityService;
import android.app.ActivityManager;
import android.app.ActivityOptions;
import android.app.ActivityTaskManager;
import android.app.PendingIntent;
import android.app.RemoteAction;
import android.app.TaskInfo;
import android.app.TaskStackListener;
import android.app.UiModeManager;
import android.content.ComponentName;
import android.content.Context;
import android.content.pm.PackageManager;
import android.content.res.Configuration;
import android.graphics.Rect;
import android.graphics.drawable.Icon;
import android.os.Binder;
import android.os.Build;
import android.util.Log;
import android.view.InsetsFrameProvider;
import android.view.WindowInsets;
import android.view.WindowManager;
import android.view.accessibility.AccessibilityManager;
import android.window.WindowContainerToken;
import android.window.WindowContainerTransaction;
import android.window.WindowOrganizer;
import java.util.ArrayList;
import java.util.List;
import java.util.function.IntConsumer;

/**
 * What the shell needs beyond the public API. Each call reports whether it
 * worked; without the permissions (see shell/role) the caller does without.
 */
final class Sys {
    private static final String TAG = "HyperFluid";
    private static final int FULLSCREEN = 1, FREEFORM = 5; // WindowConfiguration

    /** One task: an app's window, or home. */
    static final class Task {
        int id;
        ComponentName component;
        Rect bounds;
        /** (maximized: by us, or by Android, in which case it is fullScreen too.) */
        boolean maximized, fullScreen, visible, focused, home;
        /** What Android 17 puts between home and the windows, to show the wallpaper. */
        boolean backdrop;
        private WindowContainerToken token;
    }

    private Sys() {}

    /** Whether windows can be moved, minimised and closed. */
    static boolean manages(Context c) {
        return c.checkSelfPermission("android.permission.MANAGE_ACTIVITY_TASKS") == PackageManager.PERMISSION_GRANTED;
    }

    /** The tasks, the front one first. */
    static List<Task> tasks(Context c) {
        List<Task> all = new ArrayList<>();
        try {
            for (ActivityManager.RunningTaskInfo i : c.getSystemService(ActivityManager.class).getRunningTasks(100)) {
                Task t = new Task();
                t.id = i.taskId;
                t.component = i.baseActivity != null ? i.baseActivity : i.baseIntent.getComponent();
                if (t.component == null) continue;
                Object window = Configuration.class.getField("windowConfiguration").get(TaskInfo.class.getField("configuration").get(i));
                t.bounds = new Rect((Rect) window.getClass().getMethod("getBounds").invoke(window));
                t.maximized = t.fullScreen = (int) window.getClass().getMethod("getWindowingMode").invoke(window) == FULLSCREEN;
                t.visible = TaskInfo.class.getField("isVisible").getBoolean(i);
                t.home = t.component.getPackageName().equals(c.getPackageName());
                t.backdrop = t.component.getClassName().endsWith(".DesktopWallpaperActivity");
                t.token = (WindowContainerToken) TaskInfo.class.getField("token").get(i);
                all.add(t);
            }
            // (The front window has the focus: a click on home leaves it there.)
            for (Task t : all) {
                if (!t.visible || t.home || t.backdrop) continue;
                t.focused = true;
                break;
            }
        } catch (ReflectiveOperationException | SecurityException e) {
            Log.w(TAG, "no window list", e);
        }
        return all;
    }

    /** Calls back (on a Binder thread) when windows open, close or change order; null if that is unavailable. */
    static TaskStackListener listen(Runnable changed, IntConsumer fronted) {
        TaskStackListener l = new TaskStackListener() {
            @Override public void onTaskStackChanged() { changed.run(); }
            @Override public void onTaskFocusChanged(int task, boolean focused) { changed.run(); }
            @Override public void onTaskMovedToFront(ActivityManager.RunningTaskInfo t) {
                fronted.accept(t.taskId);
                changed.run();
            }
            @Override public void onTaskMovedToBack(ActivityManager.RunningTaskInfo t) { changed.run(); }
            @Override public void onTaskRemoved(int task) { changed.run(); }
        };
        try {
            ActivityTaskManager.getInstance().registerTaskStackListener(l);
            return l;
        } catch (SecurityException | LinkageError e) {
            Log.w(TAG, "no news of windows: " + e.getMessage());
            return null;
        }
    }

    static void unlisten(TaskStackListener l) {
        if (l != null) ActivityTaskManager.getInstance().unregisterTaskStackListener(l);
    }

    /**
     * Whether windows live in a layer of their own (after Android 14). To its
     * back is then not behind home, so a window that is minimised is hidden.
     */
    static final boolean LAYER = Build.VERSION.SDK_INT > 34;

    static boolean front(Context c, Task t) {
        if (LAYER && !t.home && manages(c)) unhide(t);
        try {
            c.getSystemService(ActivityManager.class).moveTaskToFront(t.id, 0);
            return true;
        } catch (SecurityException e) {
            Log.w(TAG, "can't bring a window to the front: " + e.getMessage());
            return false;
        }
    }

    /** Behind home. */
    static boolean minimize(List<Task> tasks) {
        return apply(w -> {
            for (Task t : tasks) {
                w.reorder(t.token, false);
                if (LAYER) w.setHidden(t.token, true);
            }
        });
    }

    static boolean unhide(Task t) {
        return apply(w -> w.setHidden(t.token, false));
    }

    /** To the front, the last of them foremost. */
    static boolean restore(List<Task> tasks) {
        return apply(w -> {
            for (Task t : tasks) w.reorder(t.token, true);
        });
    }

    /** To these bounds, and to the front. */
    static boolean place(Task t, Rect r) {
        return apply(w -> (LAYER ? w.setHidden(t.token, false) : w).setBounds(t.token, r).reorder(t.token, true));
    }

    /** Turns a full-screen task into a window; only right while it is out of sight, for want of a transition. */
    static boolean window(Task t, Rect r) {
        return apply(w -> w.setWindowingMode(t.token, FREEFORM).setBounds(t.token, r));
    }

    static boolean close(Task t) {
        try {
            return ActivityTaskManager.getInstance().removeTask(t.id);
        } catch (SecurityException | LinkageError e) {
            Log.w(TAG, "can't close a window: " + e.getMessage());
            return false;
        }
    }

    private interface Edit {
        void to(WindowContainerTransaction w);
    }

    private static boolean apply(Edit e) {
        try {
            WindowContainerTransaction w = new WindowContainerTransaction();
            e.to(w);
            // (At once, without an animation: startNewTransition is for SystemUI alone, which crashes on others' transitions.)
            new WindowOrganizer().applyTransaction(w);
            return true;
        } catch (RuntimeException | LinkageError x) {
            Log.w(TAG, "can't change windows: " + x.getMessage());
            return false;
        }
    }

    /** Reserves the window's area as Android's navigation bar does, so that apps stop at its edge. */
    static void reserve(WindowManager.LayoutParams p) {
        try {
            InsetsFrameProvider[] f = {new InsetsFrameProvider(new Binder(), 0, WindowInsets.Type.navigationBars())};
            WindowManager.LayoutParams.class.getField("providedInsets").set(p, f);
        } catch (ReflectiveOperationException | LinkageError e) {
            Log.w(TAG, "the taskbar covers apps", e);
        }
    }

    /** Keeps the window while an app (Settings, for one) hides those that others draw over it. */
    static void ours(Context c, WindowManager.LayoutParams p) {
        if (c.checkSelfPermission("android.permission.SYSTEM_APPLICATION_OVERLAY") != PackageManager.PERMISSION_GRANTED) return;
        try {
            WindowManager.LayoutParams.class.getMethod("setSystemApplicationOverlay", boolean.class).invoke(p, true);
        } catch (ReflectiveOperationException e) {
            Log.w(TAG, "some apps hide the taskbar", e);
        }
    }

    static void fullScreen(ActivityOptions o) {
        try {
            ActivityOptions.class.getMethod("setLaunchWindowingMode", int.class).invoke(o, FULLSCREEN);
        } catch (ReflectiveOperationException e) {
            Log.w(TAG, "no full screen", e);
        }
    }

    static void dark(Context c, boolean on) {
        try {
            c.getSystemService(UiModeManager.class).setNightMode(on ? UiModeManager.MODE_NIGHT_YES : UiModeManager.MODE_NIGHT_NO);
        } catch (SecurityException e) {
            Log.w(TAG, "can't change the theme: " + e.getMessage());
        }
    }

    /** Has Android send this for its "all apps" action, a tap on the Meta key; null: takes that back. */
    static void allApps(Context c, PendingIntent send) {
        try {
            AccessibilityManager m = c.getSystemService(AccessibilityManager.class);
            int id = AccessibilityService.GLOBAL_ACTION_ACCESSIBILITY_ALL_APPS;
            if (send == null) {
                AccessibilityManager.class.getMethod("unregisterSystemAction", int.class).invoke(m, id);
            } else {
                RemoteAction a = new RemoteAction(Icon.createWithResource(c, R.drawable.ic_grid), "Apps", "Apps", send);
                AccessibilityManager.class.getMethod("registerSystemAction", RemoteAction.class, int.class).invoke(m, a, id);
            }
        } catch (ReflectiveOperationException e) {
            Log.w(TAG, "the Meta key does nothing", e);
        }
    }

    /** Android's own notifications, or its controls. */
    static void shade(Context c, boolean controls) {
        try {
            Object bar = c.getSystemService("statusbar");
            bar.getClass().getMethod(controls ? "expandSettingsPanel" : "expandNotificationsPanel").invoke(bar);
        } catch (ReflectiveOperationException | RuntimeException e) {
            Log.w(TAG, "can't open the notifications", e);
        }
    }
}
