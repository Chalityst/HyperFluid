package com.hyperfluid.shell;

import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.BitmapShader;
import android.graphics.Canvas;
import android.graphics.Matrix;
import android.graphics.Paint;
import android.graphics.Path;
import android.graphics.Shader;
import android.graphics.drawable.AdaptiveIconDrawable;
import android.graphics.drawable.BitmapDrawable;
import android.graphics.drawable.Drawable;
import android.util.LruCache;

/** App icons on HyperFluid's plates (spec section 2, Icons). */
final class Icons {
    private static final class Cache extends LruCache<String, Bitmap> {
        Cache() {
            super(8 << 20);
        }

        @Override
        protected int sizeOf(String key, Bitmap b) {
            return b.getByteCount();
        }
    }

    private static final Cache CACHE = new Cache();

    private Icons() {}

    /** The app's icon, to be drawn {@code size} pixels wide and high. */
    static Drawable app(Context c, Apps.App a, int size) {
        // (An updated app has another folder, and so another key.)
        String key = a.component.flattenToShortString() + a.info.getApplicationInfo().sourceDir + size;
        Bitmap b = CACHE.get(key);
        if (b == null) {
            b = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888);
            Canvas on = new Canvas(b);
            int own = own(a.component.getPackageName());
            if (own != 0) draw(on, c.getDrawable(own), 0, size);
            else foreign(c, on, a.info.getIcon(0), size);
            CACHE.put(key, b);
        }
        Drawable d = new BitmapDrawable(c.getResources(), b);
        d.setBounds(0, 0, size, size);
        return d;
    }

    /** One of the design's line icons (R.drawable.ic_*) in one colour. */
    static Drawable line(Context c, int id, int color, int size) {
        Drawable d = c.getDrawable(id).mutate();
        d.setTint(color);
        d.setBounds(0, 0, size, size);
        return d;
    }

    /** Android's own apps have an icon in our design. */
    private static int own(String pkg) {
        switch (pkg) {
            case "com.android.dialer": return R.drawable.app_phone;
            case "com.android.messaging": return R.drawable.app_messaging;
            case "org.chromium.webview_shell":
            case "com.android.browser": return R.drawable.app_browser;
            case "com.android.camera2": return R.drawable.app_camera;
            case "com.android.settings": return R.drawable.app_settings;
            case "com.android.documentsui": return R.drawable.app_files;
            case "com.android.calendar": return R.drawable.app_calendar;
            case "com.android.deskclock": return R.drawable.app_clock;
            case "com.android.contacts": return R.drawable.app_contacts;
            case "com.android.gallery3d": return R.drawable.app_gallery;
            case "com.android.music": return R.drawable.app_music;
            default: return 0;
        }
    }

    /** Anyone else's icon, cut to the plate's shape or, if it has its own, set on a plate. */
    private static void foreign(Context c, Canvas on, Drawable icon, int size) {
        if (!(icon instanceof AdaptiveIconDrawable)) {
            draw(on, c.getDrawable(R.drawable.ic_plate), 0, size);
            draw(on, icon, Math.round(size * .19f), size);
            return;
        }
        AdaptiveIconDrawable a = (AdaptiveIconDrawable) icon;
        Bitmap b = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888);
        Canvas in = new Canvas(b);
        int over = -Math.round(size * AdaptiveIconDrawable.getExtraInsetFraction());
        if (a.getBackground() != null) draw(in, a.getBackground(), over, size);
        if (a.getForeground() != null) draw(in, a.getForeground(), over, size);
        Paint p = new Paint(Paint.ANTI_ALIAS_FLAG);
        p.setShader(new BitmapShader(b, Shader.TileMode.CLAMP, Shader.TileMode.CLAMP));
        on.drawPath(plate(size, 0), p);
        p.setShader(null);
        p.setStyle(Paint.Style.STROKE);
        p.setStrokeWidth(size / 48f);
        p.setColor(0x29ffffff);
        on.drawPath(plate(size, .5f), p);
    }

    private static void draw(Canvas on, Drawable d, int inset, int size) {
        if (d == null) return;
        d.setBounds(inset, inset, size - inset, size - inset);
        d.draw(on);
    }

    /** Three round corners and a tight one, {@code in} units of 48 smaller on each side. */
    private static Path plate(int size, float in) {
        float r = 15 - in, t = 5 - in, e = 48 - in;
        Path p = new Path();
        p.addRoundRect(in, in, e, e, new float[] {r, r, r, r, t, t, r, r}, Path.Direction.CW);
        Matrix m = new Matrix();
        m.setScale(size / 48f, size / 48f);
        p.transform(m);
        return p;
    }
}
