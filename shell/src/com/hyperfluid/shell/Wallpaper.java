package com.hyperfluid.shell;

import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.ColorFilter;
import android.graphics.Paint;
import android.graphics.Path;
import android.graphics.PixelFormat;
import android.graphics.Rect;
import android.graphics.drawable.Drawable;

/**
 * The waterline: flat bands of light water over deep water. Painted once per
 * size and theme into one opaque bitmap, which every later frame just copies.
 */
final class Wallpaper extends Drawable {
    /** Where the water turns deep, as a part of the height. */
    static final float PHONE = .4f, DESKTOP = .56f;

    private static Bitmap painted;
    private static String paintedFor;

    private final boolean dark;
    private final float line, dp;

    Wallpaper(Context c, float waterline) {
        Theme t = Theme.of(c);
        dark = t.dark;
        line = waterline;
        dp = c.getResources().getDisplayMetrics().density;
    }

    @Override
    public void draw(Canvas c) {
        Rect b = getBounds();
        if (!b.isEmpty()) c.drawBitmap(bitmap(b.width(), b.height()), b.left, b.top, null);
    }

    private Bitmap bitmap(int w, int h) {
        String key = w + " " + h + " " + dark + " " + line + " " + dp;
        if (!key.equals(paintedFor)) {
            painted = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
            painted.setHasAlpha(false);
            paint(new Canvas(painted), w, h);
            painted.prepareToDraw();
            paintedFor = key;
        }
        return painted;
    }

    private void paint(Canvas c, int w, int h) {
        int[] band = dark
            ? new int[] {0xff101a19, 0xff14211f, 0xff182b28, 0xff0f3b39, 0xff0c302f, 0xff0a2726, 0xff081e1e}
            : new int[] {0xffdde8e3, 0xffc6dad4, 0xffa9c9c2, 0xff1f6b66, 0xff185854, 0xff124745, 0xff0d3837};
        float y = h * line, deep = h - y, high = h * .02f;
        float[] edge = {y * .7f, y * .86f, y, y + deep * .3f, y + deep * .58f, y + deep * .82f};
        Paint p = new Paint(Paint.ANTI_ALIAS_FLAG);
        c.drawColor(band[0]);
        for (int i = 0; i < edge.length; i++) {
            Path e = wave(w, edge[i], high, i % 2 == 0 ? 1 : -1);
            e.lineTo(w * 2, h);
            e.lineTo(-w, h);
            e.close();
            p.setColor(band[i + 1]);
            c.drawPath(e, p);
        }
        p.setStyle(Paint.Style.STROKE);
        p.setStrokeWidth(dp);
        for (int i = 1; i < 5; i++) {
            p.setColor(dark ? 0xff7fb8b0 : 0xffffffff);
            p.setAlpha(Math.round(255 * (.3f - i * .055f)));
            c.drawPath(wave(w, y + i * deep * .045f, high * (1 - i * .12f), 1), p);
        }
    }

    /** One and a half swells across the width, from left of it to right of it. */
    private static Path wave(int w, float y, float high, int up) {
        float s = w / 3f;
        Path p = new Path();
        p.moveTo(-s / 2, y - high * up);
        for (int i = 0; i <= 3; i++, up = -up) {
            float x = s * (i - .5f);
            p.cubicTo(x + s * .4f, y - high * up, x + s * .6f, y + high * up, x + s, y + high * up);
        }
        return p;
    }

    @Override public int getOpacity() { return PixelFormat.OPAQUE; }
    @Override public void setAlpha(int a) {}
    @Override public void setColorFilter(ColorFilter f) {}
}
