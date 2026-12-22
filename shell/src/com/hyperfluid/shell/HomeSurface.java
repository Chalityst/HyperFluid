package com.hyperfluid.shell;

import android.content.Context;
import android.graphics.Insets;
import android.graphics.drawable.GradientDrawable;
import android.graphics.drawable.RippleDrawable;
import android.content.res.ColorStateList;
import android.text.format.DateFormat;
import android.view.GestureDetector;
import android.view.Gravity;
import android.view.InputDevice;
import android.view.MotionEvent;
import android.view.VelocityTracker;
import android.view.View;
import android.view.ViewConfiguration;
import android.view.ViewGroup;
import android.widget.TextClock;
import android.widget.TextView;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;

/**
 * The phone's home screen: the time and date at the top, then the way to the
 * search, the apps and the dock. The apps are laid out from the bottom up, so
 * that what the thumb reaches stays in place on other screens.
 */
final class HomeSurface extends ViewGroup {
    interface Host {
        void openDrawer();

        void openSearch();

        void openPanel();

        /** A long press where there is nothing. */
        void surfaceMenu(float x, float y);
    }

    private final Theme t;
    private final Host host;
    private final TextClock date, time;
    private final TextView search;
    private final View dot;
    private final List<AppCell> grid = new ArrayList<>(), docked = new ArrayList<>();
    private final GestureDetector press;
    private final boolean low;
    private Insets bars = Insets.NONE;
    private VelocityTracker speed;
    private final int slop;
    private float downX, downY;
    private boolean done;

    HomeSurface(Context c, Theme t, Host host) {
        super(c);
        this.t = t;
        this.host = host;
        slop = ViewConfiguration.get(c).getScaledTouchSlop();
        low = c.getResources().getConfiguration().screenHeightDp < 600;
        setBackground(new Wallpaper(c, Wallpaper.PHONE));
        String day = DateFormat.getBestDateTimePattern(Locale.getDefault(), "EEEEdMMMM");
        time = clock("h:mm", "HH:mm", low ? 48 : 76, 400);
        time.setLetterSpacing(-.02f);
        time.setFontFeatureSettings("tnum");
        date = clock(day, day, 16, 500);
        search = new TextView(c);
        search.setText("Search");
        search.setTextSize(0, t.sp(16));
        search.setTextColor(t.ink2);
        search.setGravity(Gravity.CENTER_VERTICAL);
        search.setCompoundDrawables(Icons.line(c, R.drawable.ic_search, t.ink2, t.dp(20)), null, null, null);
        search.setCompoundDrawablePadding(t.dp(12));
        search.setPadding(t.dp(18), 0, t.dp(18), 0);
        search.setBackground(new RippleDrawable(ColorStateList.valueOf(t.tint), round(t.dark ? 0xd9222226 : 0xe6ffffff, 26), null));
        search.setDefaultFocusHighlightEnabled(false);
        search.setOnClickListener(v -> host.openSearch());
        addView(search);
        dot = new View(c);
        dot.setBackground(round(t.onDeep, 3));
        addView(dot);
        press = new GestureDetector(c, new LongPress());
        press.setIsLongpressEnabled(true);
    }

    private final class LongPress extends GestureDetector.SimpleOnGestureListener {
        @Override
        public void onLongPress(MotionEvent e) {
            if (done) return;
            done = true;
            host.surfaceMenu(e.getRawX(), e.getRawY());
        }
    }

    private GradientDrawable round(int color, float radius) {
        GradientDrawable d = new GradientDrawable();
        d.setColor(color);
        d.setCornerRadius(t.dp(radius));
        return d;
    }

    private TextClock clock(String half, String full, float size, int weight) {
        TextClock v = new TextClock(getContext());
        v.setFormat12Hour(half);
        v.setFormat24Hour(full);
        v.setIncludeFontPadding(false);
        v.setTextSize(0, t.sp(size));
        v.setTypeface(Theme.weight(weight));
        v.setTextColor(t.glance);
        v.setShadowLayer(t.dp(6), 0, t.dp(1), 0x40000000);
        v.setSingleLine();
        addView(v);
        return v;
    }

    void setGlanceClicks(OnClickListener onDate, OnClickListener onTime) {
        date.setOnClickListener(onDate);
        time.setOnClickListener(onTime);
        // (Shortcuts for the finger; the keys go to the search and the apps.)
        date.setFocusable(false);
        time.setFocusable(false);
    }

    void setBars(Insets i) {
        if (!i.equals(bars)) {
            bars = i;
            requestLayout();
        }
    }

    int iconSize() {
        return t.dp(low ? 44 : 56);
    }

    int columns() {
        return low ? 8 : 4;
    }

    /** How many apps the grid has room for. */
    int room() {
        return low ? 8 : getResources().getConfiguration().screenHeightDp > 940 ? 12 : 8;
    }

    void setApps(List<AppCell> inGrid, List<AppCell> inDock) {
        for (AppCell c : grid) removeView(c);
        for (AppCell c : docked) removeView(c);
        grid.clear();
        docked.clear();
        grid.addAll(inGrid);
        docked.addAll(inDock);
        for (AppCell c : grid) addView(c);
        for (AppCell c : docked) addView(c);
    }

    @Override
    protected void onMeasure(int ws, int hs) {
        int w = MeasureSpec.getSize(ws), h = MeasureSpec.getSize(hs);
        setMeasuredDimension(w, h);
        int any = MeasureSpec.makeMeasureSpec(0, MeasureSpec.UNSPECIFIED);
        date.measure(MeasureSpec.makeMeasureSpec(w, MeasureSpec.AT_MOST), any);
        time.measure(MeasureSpec.makeMeasureSpec(w, MeasureSpec.AT_MOST), any);
        search.measure(exactly(dockWidth(w)), exactly(t.dp(low ? 44 : 52)));
        dot.measure(exactly(t.dp(6)), exactly(t.dp(6)));
        int cell = gridWidth(w) / columns();
        for (AppCell c : grid) c.measure(exactly(cell), any);
        for (AppCell c : docked) c.measure(exactly(dockWidth(w) / Math.max(docked.size(), 1)), exactly(dockHeight()));
    }

    private static int exactly(int v) {
        return MeasureSpec.makeMeasureSpec(v, MeasureSpec.EXACTLY);
    }

    private int gridWidth(int w) {
        return w - bars.left - bars.right - 2 * t.dp(16);
    }

    private int dockWidth(int w) {
        return Math.min(gridWidth(w), t.dp(440));
    }

    private int dockHeight() {
        return iconSize() + t.dp(8);
    }

    @Override
    protected void onLayout(boolean changed, int l, int top, int r, int b) {
        int w = r - l, h = b - top, middle = (bars.left + w - bars.right) / 2;
        int y = bars.top + t.dp(low ? 8 : 52);
        put(time, middle - time.getMeasuredWidth() / 2, y);
        y += time.getMeasuredHeight() + t.dp(low ? 0 : 4);
        put(date, middle - date.getMeasuredWidth() / 2, y);
        y += date.getMeasuredHeight() + t.dp(low ? 8 : 28);
        put(search, middle - search.getMeasuredWidth() / 2, y);
        y += search.getMeasuredHeight() + t.dp(low ? 8 : 24);

        int foot = h - bars.bottom - t.dp(low ? 8 : 20) - dockHeight();
        int from = middle - dockWidth(w) / 2;
        for (int i = 0; i < docked.size(); i++) put(docked.get(i), from + i * dockWidth(w) / docked.size(), foot);
        // (There is one page so far, so one dot.)
        foot -= t.dp(low ? 8 : 22) + dot.getMeasuredHeight();
        put(dot, middle - dot.getMeasuredWidth() / 2, foot);
        foot -= t.dp(low ? 4 : 18);

        if (grid.isEmpty()) return;
        int pitch = grid.get(0).getMeasuredHeight() + t.dp(20), rows = (room() + columns() - 1) / columns();
        rows = Math.min(rows, (grid.size() + columns() - 1) / columns());
        while (rows > 1 && foot - rows * pitch + t.dp(20) < y) rows--;
        int head = foot - rows * pitch + t.dp(20);
        for (int i = 0; i < grid.size(); i++) {
            AppCell c = grid.get(i);
            c.setVisibility(i < rows * columns() ? VISIBLE : INVISIBLE);
            put(c, bars.left + t.dp(16) + i % columns() * c.getMeasuredWidth(), head + i / columns() * pitch);
        }
    }

    private static void put(View v, int x, int y) {
        v.layout(x, y, x + v.getMeasuredWidth(), y + v.getMeasuredHeight());
    }

    // A swipe up is all apps, down the panel; it counts from 48 dp, or shorter if it was quick.

    private void track(MotionEvent e) {
        if (e.getActionMasked() == MotionEvent.ACTION_DOWN) {
            done = false;
            downX = e.getX();
            downY = e.getY();
            if (speed == null) speed = VelocityTracker.obtain();
            speed.clear();
        }
        if (speed != null) speed.addMovement(e);
    }

    @Override
    public boolean onInterceptTouchEvent(MotionEvent e) {
        track(e);
        float dy = Math.abs(e.getY() - downY);
        return e.getActionMasked() == MotionEvent.ACTION_MOVE && dy > slop && dy > Math.abs(e.getX() - downX);
    }

    @Override
    public boolean onTouchEvent(MotionEvent e) {
        track(e);
        press.onTouchEvent(e);
        int what = e.getActionMasked();
        float dx = e.getX() - downX, dy = e.getY() - downY;
        if (!done && Math.abs(dy) > Math.abs(dx)) {
            if (what == MotionEvent.ACTION_MOVE && Math.abs(dy) >= t.dp(48)) swiped(dy);
            if (what == MotionEvent.ACTION_UP && Math.abs(dy) > slop) {
                speed.computeCurrentVelocity(1000);
                float v = speed.getYVelocity();
                if (Math.abs(v) >= t.dp(600) && v * dy > 0) swiped(dy);
            }
        }
        if ((what == MotionEvent.ACTION_UP || what == MotionEvent.ACTION_CANCEL) && speed != null) {
            speed.recycle();
            speed = null;
        }
        return true;
    }

    private void swiped(float dy) {
        done = true;
        if (dy < 0) host.openDrawer();
        else host.openPanel();
    }

    @Override
    public boolean onGenericMotionEvent(MotionEvent e) {
        float v = e.getAxisValue(MotionEvent.AXIS_VSCROLL);
        if (e.getActionMasked() != MotionEvent.ACTION_SCROLL || !e.isFromSource(InputDevice.SOURCE_CLASS_POINTER) || v == 0) {
            return super.onGenericMotionEvent(e);
        }
        if (v < 0) host.openDrawer();
        else host.openPanel();
        return true;
    }
}
