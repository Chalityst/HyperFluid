package com.hyperfluid.shell;

import android.content.Context;
import android.graphics.Rect;
import android.graphics.drawable.Drawable;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.View;
import android.view.WindowManager;
import android.widget.FrameLayout;
import android.widget.LinearLayout;
import java.util.ArrayList;
import java.util.List;

/** A menu: for a right click, or the list of open windows. */
final class ContextMenu {
    private final Context context;
    private final Theme theme;
    private final LinearLayout list;
    private final List<Tile> rows = new ArrayList<>();
    private int at = -1;

    ContextMenu(Context c) {
        context = c;
        theme = Theme.of(c);
        list = new LinearLayout(c);
        list.setOrientation(LinearLayout.VERTICAL);
        int pad = theme.dp(10);
        list.setPadding(pad, pad, pad, pad);
        list.setBackground(Popup.card(theme, 22));
    }

    /** A null action: not available now. */
    ContextMenu add(int icon, String label, Runnable r) {
        return add(Icons.line(context, icon, theme.ink, 0), 20, label, r);
    }

    ContextMenu add(Drawable icon, int size, String label, Runnable r) {
        Tile t = new Tile(context, theme, false).icon(icon, size).label(label);
        t.pad = theme.dp(12);
        t.gap = theme.dp(14);
        t.setEnabled(r != null);
        t.click(() -> {
            Popup.close();
            r.run();
        });
        rows.add(t);
        list.addView(t, new LinearLayout.LayoutParams(-1, theme.dp(42)));
        return this;
    }

    ContextMenu line() {
        View v = new View(context);
        v.setBackgroundColor(theme.line);
        LinearLayout.LayoutParams p = new LinearLayout.LayoutParams(-1, Math.max(1, theme.dp(1)));
        p.setMargins(theme.dp(12), theme.dp(6), theme.dp(12), theme.dp(6));
        list.addView(v, p);
        return this;
    }

    /** With a corner at this point of the screen, moved to fit above the taskbar. */
    void show(int x, int y) {
        list.measure(View.MeasureSpec.UNSPECIFIED, View.MeasureSpec.UNSPECIFIED);
        int edge = theme.dp(8), w = Math.min(theme.dp(360), Math.max(theme.dp(236), list.getMeasuredWidth())), h = list.getMeasuredHeight();
        Rect screen = context.getSystemService(WindowManager.class).getMaximumWindowMetrics().getBounds();
        FrameLayout.LayoutParams p = new FrameLayout.LayoutParams(w, -2, Gravity.TOP | Gravity.LEFT);
        p.leftMargin = Math.max(edge, Math.min(x, screen.width() - w - edge));
        p.topMargin = Math.max(edge, Math.min(y, screen.height() - theme.dp(Taskbar.HEIGHT) - h - edge));
        Popup.show(context, list, p, this::key, null);
    }

    private boolean key(int code) {
        if (code == KeyEvent.KEYCODE_ENTER && at >= 0) {
            if (rows.get(at).isEnabled()) rows.get(at).performClick();
            return true;
        }
        if (code != KeyEvent.KEYCODE_DPAD_DOWN && code != KeyEvent.KEYCODE_DPAD_UP) return false;
        if (at >= 0) rows.get(at).setSelected(false);
        int n = rows.size();
        at = code == KeyEvent.KEYCODE_DPAD_DOWN ? (at + 1) % n : at < 0 ? n - 1 : (at + n - 1) % n;
        rows.get(at).setSelected(true);
        return true;
    }
}
