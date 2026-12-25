package com.hyperfluid.shell;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.graphics.Canvas;
import android.graphics.ColorFilter;
import android.graphics.Paint;
import android.graphics.PixelFormat;
import android.graphics.drawable.Drawable;
import android.net.ConnectivityManager;
import android.net.Network;
import android.os.BatteryManager;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.View;
import android.view.WindowManager;
import android.widget.LinearLayout;
import android.widget.TextClock;
import java.util.List;

/** The bar at the bottom of the desktop, above all windows. */
final class Taskbar extends LinearLayout {
    static final int HEIGHT = 48; // dp
    private final DesktopHome desk;
    private final Theme theme;
    private final WindowManager windows;
    private final LinearLayout list;
    private final Tile apps, status, notes;
    private boolean online;
    private int battery = -1;
    private boolean shown;
    private final Runnable refill = this::refill;

    private final BroadcastReceiver power = new BroadcastReceiver() {
        @Override
        public void onReceive(Context c, Intent i) {
            int now = i.getIntExtra(BatteryManager.EXTRA_LEVEL, 0) * 100 / Math.max(1, i.getIntExtra(BatteryManager.EXTRA_SCALE, 100));
            if (now == battery) return;
            battery = now;
            status();
        }
    };
    private final ConnectivityManager.NetworkCallback network = new ConnectivityManager.NetworkCallback() {
        @Override public void onAvailable(Network n) { online(true); }
        @Override public void onLost(Network n) { online(false); }
    };

    Taskbar(Context c, DesktopHome d) {
        super(c);
        desk = d;
        theme = Theme.of(c);
        windows = c.getSystemService(WindowManager.class);
        setGravity(Gravity.CENTER_VERTICAL);
        setPadding(theme.dp(8), 0, 0, 0);
        setBackgroundColor(theme.bar);
        apps = button(Icons.line(c, R.drawable.ic_grid, theme.ink, 0), 22, "Apps", d::toggleStart);
        add(this, apps, 44);
        add(this, button(Icons.line(c, R.drawable.ic_search, theme.ink, 0), 22, "Search", d::toggleStart), 44);
        add(this, button(Icons.line(c, R.drawable.ic_windows, theme.ink, 0), 22, "Open windows", d::windowMenu), 44);
        View rule = new View(c);
        rule.setBackgroundColor(theme.line);
        LayoutParams p = new LayoutParams(Math.max(1, theme.dp(1)), theme.dp(24));
        p.setMargins(theme.dp(6), 0, theme.dp(10), 0);
        addView(rule, p);
        list = new LinearLayout(c);
        list.setGravity(Gravity.CENTER_VERTICAL);
        addView(list, new LayoutParams(0, -1, 1));

        status = button(null, 0, "Status", () -> {
            Popup.close();
            Sys.shade(c, true);
        });
        add(this, status, 68);
        notes = button(null, 0, "Notifications", this::notifications);
        notes.setVisibility(GONE);
        add(this, notes, 36);
        LinearLayout clock = new LinearLayout(c);
        clock.setGravity(Gravity.CENTER_VERTICAL);
        clock.setPadding(theme.dp(8), 0, theme.dp(12), 0);
        clock.setClickable(true);
        clock.setOnClickListener(v -> notifications());
        clock.addView(clock("h:mm a", "HH:mm", 600));
        clock.addView(clock("EEE d MMM", "EEE d MMM", 400));
        clock.getChildAt(1).setPadding(theme.dp(10), 0, 0, 0);
        addView(clock, new LayoutParams(-2, theme.dp(40)));
        Tile desktop = button(null, 0, "Show desktop", () -> {
            Popup.close();
            desk.windows.showDesktop();
        });
        desktop.radius = 0;
        View edge = new View(c);
        edge.setBackgroundColor(theme.line);
        addView(edge, new LayoutParams(Math.max(1, theme.dp(1)), -1));
        addView(desktop, new LayoutParams(theme.dp(10), -1));
        status();
        count();
    }

    private void notifications() {
        Popup.close();
        Sys.shade(getContext(), false);
    }

    private TextClock clock(String twelve, String day, int weight) {
        TextClock t = new TextClock(getContext());
        t.setFormat12Hour(twelve);
        t.setFormat24Hour(day);
        t.setTextColor(theme.ink);
        t.setTextSize(14);
        t.setTypeface(Theme.weight(weight));
        t.setFontFeatureSettings("tnum");
        return t;
    }

    private Tile button(Drawable d, int size, String name, Runnable r) {
        Tile t = new Tile(getContext(), theme, false).icon(d, size);
        t.setContentDescription(name);
        t.setTooltipText(name);
        t.hover = theme.sunken;
        t.selected = theme.sunken;
        t.click(r);
        return t;
    }

    private void add(LinearLayout to, Tile t, int width) {
        LayoutParams p = new LayoutParams(theme.dp(width), theme.dp(40));
        p.rightMargin = theme.dp(4);
        to.addView(t, p);
    }

    /** Puts it on the screen; false if Android doesn't let it above other windows. */
    boolean show(boolean reserve) {
        WindowManager.LayoutParams p = new WindowManager.LayoutParams(-1, theme.dp(HEIGHT), WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
            WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE | WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN | WindowManager.LayoutParams.FLAG_HARDWARE_ACCELERATED,
            PixelFormat.OPAQUE);
        p.gravity = Gravity.BOTTOM;
        p.setFitInsetsTypes(0);
        p.setTitle("HyperFluid taskbar");
        Sys.ours(getContext(), p);
        if (reserve) Sys.reserve(p);
        try {
            windows.addView(this, p);
            shown = true;
        } catch (RuntimeException e) {
            Log.w("HyperFluid", "no taskbar above windows: " + e.getMessage());
        }
        return shown;
    }

    void hide() {
        if (shown) windows.removeViewImmediate(this);
        shown = false;
    }

    @Override
    protected void onAttachedToWindow() {
        super.onAttachedToWindow();
        getContext().registerReceiver(power, new IntentFilter(Intent.ACTION_BATTERY_CHANGED));
        getContext().getSystemService(ConnectivityManager.class).registerDefaultNetworkCallback(network, new Handler(Looper.getMainLooper()));
        Notes.changed = this::count;
    }

    @Override
    protected void onDetachedFromWindow() {
        Notes.changed = null;
        getContext().unregisterReceiver(power);
        getContext().getSystemService(ConnectivityManager.class).unregisterNetworkCallback(network);
        super.onDetachedFromWindow();
    }

    private void online(boolean on) {
        if (on == online) return;
        online = on;
        status();
    }

    private void count() {
        int n = Notes.count;
        notes.setVisibility(n > 0 ? VISIBLE : GONE);
        String s = n > 99 ? "99+" : String.valueOf(n);
        Paint p = new Paint(Paint.ANTI_ALIAS_FLAG);
        p.setTextAlign(Paint.Align.CENTER);
        p.setTextSize(theme.dp(12));
        p.setTypeface(Theme.weight(600));
        notes.icon(new Picture() {
            @Override
            public void draw(Canvas c) {
                float m = getBounds().width() / 2f;
                p.setColor(theme.accent);
                c.drawCircle(m, m, m, p);
                p.setColor(theme.onAccent);
                c.drawText(s, m, m - (p.ascent() + p.descent()) / 2, p);
            }
        }, 22);
        notes.setContentDescription(n + (n == 1 ? " notification" : " notifications"));
        notes.setTooltipText(notes.getContentDescription());
    }

    private void status() {
        Drawable a = Icons.line(getContext(), online ? R.drawable.ic_wifi : R.drawable.ic_wifi_off, theme.ink, 0), b = Icons.line(getContext(), R.drawable.ic_battery, theme.ink, 0);
        status.icon(new Picture() {
            @Override
            public void draw(Canvas c) {
                int s = theme.dp(20), h = getBounds().height();
                a.setBounds(0, (h - s) / 2, s, (h + s) / 2);
                b.setBounds(s + theme.dp(8), (h - s) / 2, 2 * s + theme.dp(8), (h + s) / 2);
                a.draw(c);
                b.draw(c);
            }
        }, 48);
        String s = (online ? "Internet connected" : "No internet") + (battery < 0 ? "" : ", battery " + battery + "%");
        status.setContentDescription(s);
        status.setTooltipText(s);
    }

    private abstract static class Picture extends Drawable {
        @Override public void setAlpha(int a) {}
        @Override public void setColorFilter(ColorFilter f) {}
        @Override public int getOpacity() { return PixelFormat.TRANSLUCENT; }
    }

    void startOpen(boolean on) {
        apps.setSelected(on);
    }

    @Override
    public boolean dispatchTouchEvent(MotionEvent e) {
        boolean used = super.dispatchTouchEvent(e);
        Finger.moved(e);
        return used;
    }

    /** The windows and pinned apps anew: a pinned app keeps its place while it runs. */
    void refresh() {
        Finger.whenUp(refill);
    }

    private void refill() {
        list.removeAllViews();
        List<Sys.Task> tasks = desk.windows.all();
        List<Apps.App> pins = desk.pinned();
        for (Apps.App a : pins) {
            boolean runs = false;
            for (Sys.Task t : tasks) {
                if (!a.component.getPackageName().equals(t.component.getPackageName())) continue;
                add(list, new Task(t, a), 44);
                runs = true;
            }
            if (runs) continue;
            Tile b = button(Icons.app(getContext(), a, theme.dp(28)), 28, a.label, () -> {
                Popup.close();
                desk.windows.open(a, false);
            });
            b.menu = (x, y) -> desk.pinMenu(a, x);
            add(list, b, 44);
        }
        for (Sys.Task t : tasks) {
            Apps.App a = Apps.get(getContext()).byPackage(t.component.getPackageName());
            if (a == null || !pins.contains(a)) add(list, new Task(t, a), 44);
        }
    }

    /** A window's button. */
    private final class Task extends Tile {
        private final boolean active;
        private final Paint paint = new Paint(Paint.ANTI_ALIAS_FLAG);

        Task(Sys.Task t, Apps.App a) {
            super(Taskbar.this.getContext(), Taskbar.this.theme, false);
            active = desk.windows.active(t);
            String name = desk.name(t);
            icon(a != null ? Icons.app(getContext(), a, theme.dp(28)) : Icons.line(getContext(), R.drawable.ic_maximize, theme.ink, 0), 28);
            setContentDescription(name + (active ? ", active" : desk.windows.minimized(t) ? ", minimised" : ", open"));
            setTooltipText(name);
            hover = theme.sunken;
            selected = theme.sunken;
            setSelected(active);
            click(() -> {
                Popup.close();
                desk.windows.toggle(t);
            });
            menu = (x, y) -> desk.taskMenu(t, a, x);
        }

        @Override
        protected void onDraw(Canvas c) {
            super.onDraw(c);
            paint.setColor(active ? theme.accent : theme.ink2);
            float half = theme.dp(active ? 9 : 3), x = getWidth() / 2f, y = getHeight() - theme.dp(3);
            c.drawRoundRect(x - half, y, x + half, y + theme.dp(3), theme.dp(2), theme.dp(2), paint);
        }
    }
}
