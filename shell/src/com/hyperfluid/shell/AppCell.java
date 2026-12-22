package com.hyperfluid.shell;

import android.content.Context;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.graphics.Rect;
import android.graphics.drawable.Drawable;
import android.text.TextPaint;
import android.text.TextUtils;
import android.view.View;

/** An app to tap: its icon with the name below it, beside it (a search result) or not shown (the dock). */
final class AppCell extends View {
    enum Kind { GRID, ROW, DOCK }

    private final Kind kind;
    private final int size, pad, gap, radius, focus;
    private final TextPaint text = new TextPaint(Paint.ANTI_ALIAS_FLAG);
    private final Paint fill = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final Paint.FontMetrics metrics;
    private final int plain, marked, tint;
    private Drawable icon;
    private String label = "";
    private CharSequence shown = "";
    private boolean first;

    /** {@code size}: the icon's, in pixels. {@code color}: the name's. */
    AppCell(Context c, Theme t, Kind kind, int size, int color) {
        super(c);
        this.kind = kind;
        this.size = size;
        boolean row = kind == Kind.ROW;
        pad = t.dp(row ? 16 : 4);
        gap = t.dp(row ? 16 : 7);
        radius = t.dp(18);
        focus = t.accent;
        plain = color;
        marked = t.onTint;
        tint = t.tint;
        text.setTextSize(t.sp(row ? 16 : 12));
        text.setTypeface(Theme.weight(row ? 500 : 400));
        // (White names stand on the wallpaper, whatever its colour there.)
        if (color == 0xffffffff && !row) text.setShadowLayer(t.dp(3), 0, t.dp(1), 0x66000000);
        metrics = text.getFontMetrics();
        fill.setStrokeWidth(t.dp(2));
        setMinimumHeight(t.dp(row ? 60 : 48));
        setClickable(true);
        setFocusable(true);
        setDefaultFocusHighlightEnabled(false);
    }

    void show(Drawable icon, String label) {
        this.icon = icon;
        this.label = label;
        setContentDescription(label);
        fit(getWidth());
        invalidate();
    }

    /** Marks the search result that Enter opens. */
    void setFirst(boolean on) {
        if (first != on) {
            first = on;
            invalidate();
        }
    }

    /** Where the icon is on the screen: an app opens from here. */
    Rect iconOnScreen() {
        int[] at = new int[2];
        getLocationOnScreen(at);
        Rect r = new Rect(0, 0, size, size);
        r.offset(at[0] + left(), at[1] + top());
        return r;
    }

    private int left() {
        return kind == Kind.ROW ? pad : (getWidth() - size) / 2;
    }

    private int top() {
        return kind == Kind.GRID ? pad : (getHeight() - size) / 2;
    }

    private void fit(int width) {
        int room = kind == Kind.ROW ? width - 2 * pad - size - gap : width - pad;
        shown = kind == Kind.DOCK || room <= 0 ? "" : TextUtils.ellipsize(label, text, room, TextUtils.TruncateAt.END);
    }

    @Override
    protected void onMeasure(int w, int h) {
        int name = Math.max(Math.round(metrics.descent - metrics.ascent), 0);
        int high = kind == Kind.GRID ? size + gap + name + 2 * pad : size + 2 * (kind == Kind.ROW ? gap / 2 : pad);
        setMeasuredDimension(getDefaultSize(size + 2 * pad, w), resolveSize(Math.max(high, getSuggestedMinimumHeight()), h));
    }

    @Override
    protected void onSizeChanged(int w, int h, int ow, int oh) {
        fit(w);
        setPivotX(left() + size / 2f);
        setPivotY(top() + size / 2f);
    }

    @Override
    protected void onDraw(Canvas c) {
        boolean ring = isFocused() && !isInTouchMode();
        if (first) {
            fill.setStyle(Paint.Style.FILL);
            fill.setColor(tint);
            c.drawRoundRect(0, 0, getWidth(), getHeight(), radius, radius, fill);
        }
        if (ring) {
            fill.setStyle(Paint.Style.STROKE);
            fill.setColor(kind == Kind.ROW || plain != 0xffffffff ? focus : plain);
            float in = fill.getStrokeWidth() / 2;
            c.drawRoundRect(in, in, getWidth() - in, getHeight() - in, radius, radius, fill);
        }
        if (icon != null) {
            c.save();
            c.translate(left(), top());
            icon.draw(c);
            c.restore();
        }
        if (shown.length() == 0) return;
        text.setColor(first ? marked : plain);
        float x, y;
        if (kind == Kind.ROW) {
            x = pad + size + gap;
            y = (getHeight() - metrics.ascent - metrics.descent) / 2;
        } else {
            x = (getWidth() - text.measureText(shown, 0, shown.length())) / 2;
            y = top() + size + gap - metrics.ascent;
        }
        c.drawText(shown, 0, shown.length(), x, y, text);
    }

    @Override
    protected void onFocusChanged(boolean on, int direction, Rect from) {
        super.onFocusChanged(on, direction, from);
        invalidate();
    }

    @Override
    public void setPressed(boolean on) {
        if (on != isPressed() && kind != Kind.ROW) animate().scaleX(on ? .94f : 1).scaleY(on ? .94f : 1).setDuration(100);
        super.setPressed(on);
    }
}
