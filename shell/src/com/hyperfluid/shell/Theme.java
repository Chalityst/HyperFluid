package com.hyperfluid.shell;

import android.content.Context;
import android.content.res.Configuration;
import android.graphics.Typeface;

/** The design's colours and sizes, for the light or the dark theme. */
final class Theme {
    final boolean dark;
    final int ground, surface, raised, sunken, bar, dock, ink, ink2, line, accent, onAccent, tint, onTint, signal, danger, glance, glance2;
    final int onDeep = 0xffffffff;
    private final float density, scaled;

    static Theme of(Context c) {
        return new Theme(c);
    }

    private Theme(Context c) {
        Configuration k = c.getResources().getConfiguration();
        dark = (k.uiMode & Configuration.UI_MODE_NIGHT_MASK) == Configuration.UI_MODE_NIGHT_YES;
        density = c.getResources().getDisplayMetrics().density;
        scaled = density * Math.min(k.fontScale, 1.3f);
        ground = pick(0xfff4f4f7, 0xff000000);
        surface = pick(0xffffffff, 0xff17171a);
        raised = pick(0xffffffff, 0xff222226);
        sunken = pick(0xffe9e9ee, 0xff101013);
        bar = pick(0xfff8f8fa, 0xff141417);
        dock = pick(0xfff8f8fa, 0xff141417);
        ink = pick(0xff101012, 0xfff6f6f8);
        ink2 = pick(0xff6a6a72, 0xffa0a0a8);
        line = pick(0xffe1e1e6, 0xff303036);
        accent = pick(0xff2f6bff, 0xff6f9bff);
        onAccent = pick(0xffffffff, 0xff06153a);
        tint = pick(0xffe3ebff, 0xff1e2c52);
        onTint = pick(0xff1746b8, 0xffc9d8ff);
        signal = 0xffff7a1a;
        danger = 0xffe5484d;
        glance = 0xffffffff;
        glance2 = 0xe6ffffff;
    }

    private int pick(int light, int night) {
        return dark ? night : light;
    }

    int dp(float v) {
        return Math.round(v * density);
    }

    float sp(float v) {
        return v * scaled;
    }

    static Typeface weight(int w) {
        return Typeface.create(Typeface.create("sans-serif", Typeface.NORMAL), w, false);
    }
}
