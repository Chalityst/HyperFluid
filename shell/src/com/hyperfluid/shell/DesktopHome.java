package com.hyperfluid.shell;

import android.app.Activity;
import android.widget.TextView;

/** The desktop's home screen. */
final class DesktopHome implements HomeActivity.Screen {
    DesktopHome(Activity a) {
        TextView t = new TextView(a);
        t.setText("Desktop: " + Apps.get(a).all().size() + " apps");
        t.setBackgroundColor(Theme.of(a).ground);
        a.setContentView(t);
    }

    @Override public void onNewIntent() {}
    @Override public void onConfigurationChanged() {}
    @Override public boolean onBack() { return false; }
    @Override public void onDestroy() {}
}
