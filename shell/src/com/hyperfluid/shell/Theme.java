package com.hyperfluid.shell;

import android.content.Context;
import android.content.res.Configuration;
import android.graphics.Typeface;

/** The design's tokens (spec section 2), for the light or the dark theme. */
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
        scaled = density * k.fontScale;
        ground = pick(0xffe7edea, 0xff0b1211);
        surface = pick(0xfff6f9f7, 0xff141e1c);
        raised = pick(0xffffffff, 0xff1d2927);
        sunken = pick(0xffdbe4e0, 0xff0f1716);
        bar = pick(0xfff6f9f7, 0xff111a19);
        dock = pick(0xff0a2c2b, 0xff061817);
        ink = pick(0xff12211f, 0xffe6efec);
        ink2 = pick(0xff4a5d59, 0xff9fb3ae);
        line = pick(0xffc6d3ce, 0xff30403d);
        accent = pick(0xff0b6e69, 0xff6ccbc2);
        onAccent = pick(0xffffffff, 0xff062b29);
        tint = pick(0xffcde5e0, 0xff1e4542);
        onTint = pick(0xff07423f, 0xffc6ede7);
        signal = pick(0xffb4540a, 0xfff2a65a);
        danger = pick(0xffb3372b, 0xfff08a7c);
        glance = pick(0xff12211f, 0xffe6efec);
        glance2 = pick(0xff36504b, 0xffa5bbb5);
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
