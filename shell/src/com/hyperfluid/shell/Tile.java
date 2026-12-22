package com.hyperfluid.shell;

import android.content.Context;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.graphics.drawable.Drawable;
import android.text.TextPaint;
import android.text.TextUtils;
import android.view.MotionEvent;
import android.view.View;
import android.view.accessibility.AccessibilityNodeInfo;

/** An icon and a label that can be clicked: beside each other (a row) or the label below (a cell). */
class Tile extends View {
    /** Opens a context menu at a point of the screen. */
    interface Menu {
        void at(int x, int y);
    }

    final Theme theme;
    private final boolean cell;
    private final Paint fill = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final TextPaint text = new TextPaint(Paint.ANTI_ALIAS_FLAG);
    private Drawable icon;
    private int iconSize;
    private String label = "";
    private boolean hovered;
    /** Colours; a fill of 0 is none. */
    int ink, hover, selected;
    float radius, pad, gap;
    Menu menu;

    Tile(Context c, Theme t, boolean cell) {
        super(c);
        theme = t;
        this.cell = cell;
        ink = t.ink;
        hover = t.tint;
        selected = t.tint;
        radius = t.dp(12);
        pad = t.dp(8);
        gap = t.dp(cell ? 7 : 10);
        text(cell ? 12 : 14, 400);
        setClickable(true);
    }

    Tile text(float sp, int weight) {
        text.setTextSize(theme.sp(sp));
        text.setTypeface(Theme.weight(weight));
        return this;
    }

    /** So that the label can be read on a picture. */
    Tile shadow() {
        text.setShadowLayer(theme.dp(3), 0, theme.dp(1), 0x73000000);
        return this;
    }

    Tile icon(Drawable d, int dp) {
        icon = d;
        iconSize = theme.dp(dp);
        invalidate();
        return this;
    }

    Tile label(String s) {
        label = s;
        setContentDescription(s);
        requestLayout();
        invalidate();
        return this;
    }

    Tile click(Runnable r) {
        setOnClickListener(v -> r.run());
        return this;
    }

    @Override
    protected void onMeasure(int w, int h) {
        float want = cell ? iconSize + 2 * pad : 2 * pad + iconSize + (label.isEmpty() ? 0 : gap + text.measureText(label));
        int high = theme.dp(cell ? 8 : 0) + iconSize + (cell ? Math.round(gap + text.getFontSpacing() + theme.dp(8)) : 0);
        setMeasuredDimension(resolveSize((int) Math.ceil(want), w), resolveSize(high, h));
    }

    @Override
    protected void onDraw(Canvas c) {
        float w = getWidth(), h = getHeight();
        int back = isSelected() ? selected : hovered && isEnabled() ? hover : 0;
        if (back != 0) {
            fill.setColor(back);
            c.drawRoundRect(0, 0, w, h, radius, radius, fill);
        }
        text.setColor(back == theme.tint ? theme.onTint : ink);
        int alpha = isEnabled() ? 255 : 97;
        text.setAlpha(alpha);
        float x = cell ? (w - iconSize) / 2 : label.isEmpty() ? (w - iconSize) / 2 : pad, y = cell ? theme.dp(8) : (h - iconSize) / 2;
        if (icon != null) {
            icon.setBounds(0, 0, iconSize, iconSize);
            icon.setAlpha(alpha);
            c.save();
            c.translate(Math.round(x), Math.round(y));
            if (isPressed()) c.scale(.94f, .94f, iconSize / 2f, iconSize / 2f);
            icon.draw(c);
            c.restore();
        }
        if (cell) {
            String s = TextUtils.ellipsize(label, text, w - theme.dp(4), TextUtils.TruncateAt.END).toString();
            c.drawText(s, (w - text.measureText(s)) / 2, y + iconSize + gap - text.ascent(), text);
            return;
        }
        x += icon == null ? 0 : iconSize + gap;
        if (!label.isEmpty() && w - pad > x) {
            c.drawText(TextUtils.ellipsize(label, text, w - pad - x + 1, TextUtils.TruncateAt.END).toString(), x, (h - text.ascent() - text.descent()) / 2, text);
        }
    }

    @Override
    public boolean onHoverEvent(MotionEvent e) {
        int a = e.getActionMasked();
        if (a == MotionEvent.ACTION_HOVER_ENTER || a == MotionEvent.ACTION_HOVER_EXIT) {
            hovered = a == MotionEvent.ACTION_HOVER_ENTER;
            invalidate();
        }
        return super.onHoverEvent(e);
    }

    @Override
    protected void drawableStateChanged() {
        super.drawableStateChanged();
        invalidate();
    }

    /** (The mouse's second button, or a long press.) */
    @Override
    public boolean showContextMenu(float x, float y) {
        if (menu == null) return false;
        int[] at = new int[2];
        getLocationOnScreen(at);
        menu.at(at[0] + Math.round(x), at[1] + Math.round(y));
        return true;
    }

    @Override
    public void onInitializeAccessibilityNodeInfo(AccessibilityNodeInfo i) {
        super.onInitializeAccessibilityNodeInfo(i);
        i.setClassName("android.widget.Button");
    }
}
