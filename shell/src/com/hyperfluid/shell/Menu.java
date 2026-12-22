package com.hyperfluid.shell;

import android.content.Context;
import android.graphics.Rect;
import android.graphics.drawable.ColorDrawable;
import android.graphics.drawable.Drawable;
import android.graphics.drawable.GradientDrawable;
import android.graphics.drawable.StateListDrawable;
import android.text.TextUtils;
import android.transition.Fade;
import android.view.Gravity;
import android.view.View;
import android.widget.LinearLayout;
import android.widget.PopupWindow;
import android.widget.TextView;

/** What a long press offers, on a card with a title. */
final class Menu {
    private final Context c;
    private final Theme t;
    private final LinearLayout rows;
    private PopupWindow window;
    private int count;

    Menu(Context c, Theme t, String title) {
        this.c = c;
        this.t = t;
        rows = new LinearLayout(c);
        rows.setOrientation(LinearLayout.VERTICAL);
        rows.setPadding(t.dp(8), t.dp(8), t.dp(8), t.dp(8));
        TextView v = new TextView(c);
        v.setText(title);
        v.setTextSize(0, t.sp(22));
        v.setTypeface(Theme.weight(600));
        v.setTextColor(t.ink);
        v.setSingleLine();
        v.setEllipsize(TextUtils.TruncateAt.END);
        v.setMaxWidth(t.dp(300));
        v.setPadding(t.dp(16), t.dp(14), t.dp(16), t.dp(10));
        rows.addView(v);
    }

    Menu add(int icon, String text, Runnable then) {
        return add(Icons.line(c, icon, t.ink, t.dp(22)), text, then);
    }

    Menu add(Drawable icon, String text, Runnable then) {
        TextView v = new TextView(c);
        v.setText(text);
        v.setTextSize(0, t.sp(16));
        v.setTypeface(Theme.weight(400));
        v.setTextColor(t.ink);
        v.setSingleLine();
        v.setEllipsize(TextUtils.TruncateAt.END);
        v.setGravity(Gravity.CENTER_VERTICAL);
        v.setMinHeight(t.dp(52));
        v.setMinWidth(t.dp(248));
        v.setMaxWidth(t.dp(300));
        v.setPadding(t.dp(16), 0, t.dp(16), 0);
        v.setCompoundDrawablePadding(t.dp(16));
        if (icon != null) icon.setBounds(0, 0, t.dp(22), t.dp(22));
        v.setCompoundDrawables(icon, null, null, null);
        GradientDrawable on = new GradientDrawable();
        on.setColor(t.tint);
        on.setCornerRadius(t.dp(18));
        StateListDrawable back = new StateListDrawable();
        back.addState(new int[] {android.R.attr.state_pressed}, on);
        back.addState(new int[] {android.R.attr.state_focused}, on);
        back.addState(new int[] {}, new ColorDrawable(0));
        v.setBackground(back);
        v.setFocusable(true);
        v.setDefaultFocusHighlightEnabled(false);
        v.setOnClickListener(x -> {
            close();
            then.run();
        });
        rows.addView(v, LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT);
        count++;
        return this;
    }

    void line() {
        if (count == 0) return;
        View v = new View(c);
        v.setBackgroundColor(t.line);
        LinearLayout.LayoutParams p = new LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, Math.max(1, t.dp(1)));
        p.setMargins(t.dp(16), t.dp(6), t.dp(16), t.dp(6));
        rows.addView(v, p);
    }

    /** Beside {@code spot} on the screen: above it if there is room, else below. */
    void show(View in, Rect spot) {
        int any = View.MeasureSpec.makeMeasureSpec(0, View.MeasureSpec.UNSPECIFIED);
        rows.measure(any, any);
        int w = rows.getMeasuredWidth(), h = rows.getMeasuredHeight(), gap = t.dp(8), side = t.dp(12);
        GradientDrawable back = new GradientDrawable();
        back.setColor(t.surface);
        back.setCornerRadius(t.dp(26));
        window = new PopupWindow(rows, w, h, true);
        window.setBackgroundDrawable(back);
        window.setElevation(t.dp(12));
        window.setEnterTransition(new Fade().setDuration(150));
        window.setExitTransition(new Fade().setDuration(100));
        int x = Math.max(side, Math.min(spot.centerX() - w / 2, in.getWidth() - w - side));
        int y = spot.top - gap - h;
        if (y < t.dp(32)) y = Math.max(t.dp(32), Math.min(spot.bottom + gap, in.getHeight() - h - t.dp(56)));
        window.showAtLocation(in, Gravity.NO_GRAVITY, x, y);
    }

    void close() {
        if (window != null) window.dismiss();
    }
}
