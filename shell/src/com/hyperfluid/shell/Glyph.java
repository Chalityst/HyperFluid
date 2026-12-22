package com.hyperfluid.shell;

import android.content.Context;
import android.graphics.Canvas;
import android.graphics.ColorFilter;
import android.graphics.Paint;
import android.graphics.Path;
import android.graphics.PixelFormat;
import android.graphics.drawable.Drawable;
import android.util.PathParser;
import java.util.Map;

/** The desktop's line icons: res/drawable/ic_&lt;name&gt;, or where there is none, the paths here (from design/icons/tray). */
final class Glyph extends Drawable {
    private static final Map<String, String> PATHS = Map.ofEntries(
        Map.entry("search", "M4.5 11a6.5 6.5 0 1 1 13 0a6.5 6.5 0 1 1-13 0M16 16l4.5 4.5"),
        Map.entry("grid", "M6 6h.01M12 6h.01M18 6h.01M6 12h.01M12 12h.01M18 12h.01M6 18h.01M12 18h.01M18 18h.01"),
        Map.entry("windows", "M6 8.5h7a2 2 0 0 1 2 2v7a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2v-7a2 2 0 0 1 2-2ZM8.500 5h9A2.500 2.500 0 0 1 20 7.500v8"),
        Map.entry("folder", "M3.5 7.5A2 2 0 0 1 5.5 5.5h4l2 2.5h7a2 2 0 0 1 2 2V17a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2Z"),
        Map.entry("moon", "M19.5 14A8 8 0 1 1 10 4.5 6.5 6.5 0 0 0 19.5 14Z"),
        Map.entry("sun", "M8 12a4 4 0 1 1 8 0a4 4 0 1 1-8 0M12 3v2M12 19v2M3 12h2M19 12h2M5.6 5.6L7 7M17 17l1.4 1.4M18.4 5.6L17 7M7 17l-1.4 1.4"),
        Map.entry("sliders", "M4 8h8M18 8h2M4 16h2M12 16h8M12.5 8a2.5 2.5 0 1 1 5 0a2.5 2.5 0 1 1-5 0M6.5 16a2.5 2.5 0 1 1 5 0a2.5 2.5 0 1 1-5 0"),
        Map.entry("phone_mode", "M9.8 3h4.4a2.8 2.8 0 0 1 2.8 2.8v12.4a2.8 2.8 0 0 1-2.8 2.8H9.8A2.8 2.8 0 0 1 7 18.2V5.8A2.8 2.8 0 0 1 9.8 3ZM11 18h2"),
        Map.entry("snap_left", "M6 5h12a2.5 2.5 0 0 1 2.5 2.5v9A2.5 2.5 0 0 1 18 19H6a2.5 2.5 0 0 1-2.5-2.5v-9A2.5 2.5 0 0 1 6 5ZM6 7.5h5v9H6ZM8.5 8v8"),
        Map.entry("snap_right", "M6 5h12a2.5 2.5 0 0 1 2.5 2.5v9A2.5 2.5 0 0 1 18 19H6a2.5 2.5 0 0 1-2.5-2.5v-9A2.5 2.5 0 0 1 6 5ZM13 7.5h5v9h-5ZM15.5 8v8"),
        Map.entry("maximize", "M8.5 5.5h7a3 3 0 0 1 3 3v7a3 3 0 0 1-3 3h-7a3 3 0 0 1-3-3v-7a3 3 0 0 1 3-3Z"),
        Map.entry("minimize", "M6 17h12"),
        Map.entry("restore", "M7 8.5h6a2.5 2.5 0 0 1 2.5 2.5v6a2.5 2.5 0 0 1-2.5 2.5H7A2.5 2.5 0 0 1 4.5 17v-6A2.5 2.5 0 0 1 7 8.5ZM9 5.5h7a3.5 3.5 0 0 1 3.5 3.5v7"),
        Map.entry("close", "M6.5 6.5l11 11M17.5 6.5l-11 11"),
        Map.entry("pin", "M9 4h6l-.8 6 2.8 3.5H7L9.8 10ZM12 13.5V20"),
        Map.entry("power", "M12 3.5V11M7 6.5a7.5 7.5 0 1 0 10 0"),
        Map.entry("wifi", "M3.5 9.5a12.5 12.5 0 0 1 17 0M6.8 13a7.8 7.8 0 0 1 10.4 0M10 16.5a3.2 3.2 0 0 1 4 0M12 19.5v.01"),
        Map.entry("wifi_off", "M3.5 9.5a12.5 12.5 0 0 1 5-2.9M12.5 6a12.5 12.5 0 0 1 8 3.5M6.8 13a7.8 7.8 0 0 1 4-1.9M10 16.5a3.2 3.2 0 0 1 4 0M4 3.5l16 17"),
        Map.entry("battery", "M5.5 7.5h11a2.5 2.5 0 0 1 2.5 2.5v4a2.5 2.5 0 0 1-2.5 2.5h-11A2.5 2.5 0 0 1 3 14v-4a2.5 2.5 0 0 1 2.5-2.5ZM21.5 10.5v3M6.5 12h7"),
        Map.entry("bell", "M5.5 17c1.3-1.5 1.5-3 1.5-6a5 5 0 0 1 10 0c0 3 .2 4.5 1.5 6ZM10 20h4"),
        Map.entry("desktop", "M5.5 4.5h13A2.5 2.5 0 0 1 21 7v7a2.5 2.5 0 0 1-2.5 2.5h-13A2.5 2.5 0 0 1 3 14V7a2.5 2.5 0 0 1 2.5-2.5ZM8.5 20h7"));

    private final Path path;
    private final Paint paint = new Paint(Paint.ANTI_ALIAS_FLAG);

    private Glyph(String name) {
        path = PathParser.createPathFromPathData(PATHS.getOrDefault(name, "M0 0"));
        paint.setStyle(Paint.Style.STROKE);
        paint.setStrokeWidth(name.equals("grid") ? 3 : 1.75f);
        paint.setStrokeCap(Paint.Cap.ROUND);
        paint.setStrokeJoin(Paint.Join.ROUND);
    }

    static Drawable of(Context c, String name, int colour) {
        int id = c.getResources().getIdentifier("ic_" + name, "drawable", c.getPackageName());
        Drawable d = id != 0 ? c.getDrawable(id).mutate() : new Glyph(name);
        d.setTint(colour);
        return d;
    }

    @Override
    public void draw(Canvas c) {
        c.save();
        c.translate(getBounds().left, getBounds().top);
        c.scale(getBounds().width() / 24f, getBounds().height() / 24f);
        c.drawPath(path, paint);
        c.restore();
    }

    @Override public void setTintList(android.content.res.ColorStateList t) { paint.setColor(t == null ? 0xff000000 : t.getDefaultColor()); }
    @Override public void setAlpha(int a) { paint.setAlpha(a); }
    @Override public void setColorFilter(ColorFilter f) { paint.setColorFilter(f); }
    @Override public int getOpacity() { return PixelFormat.TRANSLUCENT; }
}
