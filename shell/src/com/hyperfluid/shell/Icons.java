package com.hyperfluid.shell;

import android.content.Context;
import android.graphics.drawable.Drawable;

/** App icons on HyperFluid's plates (spec section 2, Icons). */
final class Icons {
    private Icons() {}

    /** The app's icon, to be drawn {@code size} pixels wide and high. */
    static Drawable app(Context c, Apps.App a, int size) {
        Drawable d = a.info.getIcon(0);
        d.setBounds(0, 0, size, size);
        return d;
    }
}
