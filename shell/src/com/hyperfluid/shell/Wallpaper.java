package com.hyperfluid.shell;

import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.ColorFilter;
import android.graphics.LinearGradient;
import android.graphics.Paint;
import android.graphics.PixelFormat;
import android.graphics.RadialGradient;
import android.graphics.Rect;
import android.graphics.Shader;
import android.graphics.drawable.Drawable;

/**
 * A soft gradient with two large blurred lights in it. Painted once per size
 * and theme into an opaque bitmap, which every later frame just copies.
 */
final class Wallpaper extends Drawable {
    /** How far down the larger light is, as a part of the height. */
    static final float PHONE = .4f, DESKTOP = .56f;

    /** The small copy's scale; stretching it smooths it further. */
    private static final int SMALL = 8;

    // (The picture, and the one behind sheets.)
    private static final Bitmap[] PAINTED = new Bitmap[2];
    private static final String[] PAINTED_FOR = new String[2];

    private final boolean dark, behind;
    private final float light;
    private final Paint copy = new Paint(Paint.FILTER_BITMAP_FLAG);

    Wallpaper(Context c, float light) {
        this(c, light, false);
    }

    private Wallpaper(Context c, float light, boolean behind) {
        dark = Theme.of(c).dark;
        this.light = light;
        this.behind = behind;
    }

    /** What a sheet over the wallpaper lies on: looks like frosted glass, costs one copy. */
    static Drawable frosted(Context c, float light) {
        return new Wallpaper(c, light, true);
    }

    @Override
    public void draw(Canvas c) {
        Rect b = getBounds();
        if (b.isEmpty()) return;
        if (behind) c.drawBitmap(bitmap(b.width() / SMALL + 1, b.height() / SMALL + 1), null, b, copy);
        else c.drawBitmap(bitmap(b.width(), b.height()), b.left, b.top, null);
    }

    private Bitmap bitmap(int w, int h) {
        int slot = behind ? 1 : 0;
        String key = w + " " + h + " " + dark + " " + light;
        if (!key.equals(PAINTED_FOR[slot])) {
            Bitmap b = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
            b.setHasAlpha(false);
            Canvas on = new Canvas(b);
            paint(on, w, h);
            if (behind) on.drawColor(dark ? 0xa6000000 : 0xb3f4f4f7);
            b.prepareToDraw();
            PAINTED[slot] = b;
            PAINTED_FOR[slot] = key;
        }
        return PAINTED[slot];
    }

    private void paint(Canvas c, int w, int h) {
        Paint p = new Paint();
        p.setDither(true);
        int[] base = dark ? new int[] {0xff0c1a3f, 0xff1b1440, 0xff2b1230} : new int[] {0xff4a86ee, 0xff7a78e6, 0xffc47fc4};
        p.setShader(new LinearGradient(w * .2f, 0, w * .8f, h, base, null, Shader.TileMode.CLAMP));
        c.drawRect(0, 0, w, h, p);
        float r = Math.max(w, h);
        light(c, p, w * 1.02f, h * light, r * .46f, dark ? 0x8f8a3f7c : 0xd9ff9fae);
        light(c, p, w * -.05f, h * (light + .38f), r * .42f, dark ? 0x8c1a5f8f : 0xcc4fc3f0);
    }

    /** Full in the middle and gone at {@code r}, along a smooth curve. */
    private static void light(Canvas c, Paint p, float x, float y, float r, int color) {
        int n = 12;
        int[] colors = new int[n + 1];
        for (int i = 0; i <= n; i++) {
            float d = (float) i / n, left = 1 - d * d * (3 - 2 * d);
            colors[i] = Math.round((color >>> 24) * left) << 24 | color & 0xffffff;
        }
        p.setShader(new RadialGradient(x, y, r, colors, null, Shader.TileMode.CLAMP));
        c.drawRect(x - r, y - r, x + r, y + r, p);
    }

    @Override public int getOpacity() { return PixelFormat.OPAQUE; }
    @Override public void setAlpha(int a) {}
    @Override public void setColorFilter(ColorFilter f) {}
}
