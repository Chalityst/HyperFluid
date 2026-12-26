package com.hyperfluid.shell;

import android.content.Context;
import android.graphics.PixelFormat;
import android.graphics.drawable.GradientDrawable;
import android.util.Log;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.View;
import android.view.WindowManager;
import android.view.animation.PathInterpolator;
import android.widget.FrameLayout;

/** The one thing open above the taskbar. Its window covers the desktop, so a click beside it only closes it. */
final class Popup {
    interface Keys {
        boolean press(int code);
    }

    private static Popup open;
    private final WindowManager windows;
    private final FrameLayout root;
    private final Runnable closed;

    /** A card's ground. */
    static GradientDrawable card(Theme t, int radius) {
        GradientDrawable g = new GradientDrawable();
        g.setColor(t.raised);
        g.setCornerRadius(t.dp(radius));
        return g;
    }

    private Popup(Context c, View panel, FrameLayout.LayoutParams place, Keys keys, Runnable closed) {
        this.closed = closed;
        windows = c.getSystemService(WindowManager.class);
        Theme theme = Theme.of(c);
        root = new FrameLayout(c) {
            @Override
            public boolean dispatchKeyEvent(KeyEvent e) {
                if (e.getKeyCode() == KeyEvent.KEYCODE_ESCAPE || e.getKeyCode() == KeyEvent.KEYCODE_BACK) {
                    // (On release, or the window below would get that as a "back" of its own.)
                    if (e.getAction() == KeyEvent.ACTION_UP) close();
                    return true;
                }
                if (e.getAction() == KeyEvent.ACTION_DOWN && keys != null && keys.press(e.getKeyCode())) return true;
                return super.dispatchKeyEvent(e);
            }

            @Override
            public boolean onTouchEvent(MotionEvent e) {
                if (e.getActionMasked() == MotionEvent.ACTION_DOWN) close();
                return true;
            }
        };
        root.setFocusableInTouchMode(true);
        panel.setClickable(true);
        panel.setElevation(theme.dp(12));
        root.addView(panel, place);
        WindowManager.LayoutParams p = new WindowManager.LayoutParams(-1, windows.getMaximumWindowMetrics().getBounds().height() - theme.dp(Taskbar.HEIGHT),
            WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
            // (Without the first it would get the clicks on the taskbar too.)
            WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL | WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN | WindowManager.LayoutParams.FLAG_HARDWARE_ACCELERATED,
            PixelFormat.TRANSLUCENT);
        p.gravity = Gravity.TOP | Gravity.LEFT;
        p.setFitInsetsTypes(0);
        p.softInputMode = WindowManager.LayoutParams.SOFT_INPUT_ADJUST_NOTHING;
        p.setTitle("HyperFluid panel");
        Sys.ours(c, p);
        windows.addView(root, p);
        root.requestFocus();
        panel.setAlpha(0);
        panel.setTranslationY(theme.dp(24));
        panel.animate().alpha(1).translationY(0).setDuration(150).setInterpolator(new PathInterpolator(.2f, 0, 0, 1));
    }

    static void show(Context c, View panel, FrameLayout.LayoutParams place, Keys keys, Runnable closed) {
        close();
        try {
            open = new Popup(c, panel, place, keys, closed);
        } catch (RuntimeException e) {
            Log.w("HyperFluid", "no pop-ups", e);
            if (closed != null) closed.run();
        }
    }

    static void close() {
        Popup p = open;
        if (p == null) return;
        open = null;
        p.windows.removeViewImmediate(p.root);
        if (p.closed != null) p.closed.run();
    }
}
