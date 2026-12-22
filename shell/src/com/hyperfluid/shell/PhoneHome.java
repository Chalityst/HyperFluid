package com.hyperfluid.shell;

import android.app.Activity;
import android.widget.TextView;

/** The phone's home screen. */
final class PhoneHome implements HomeActivity.Screen {
    PhoneHome(Activity a) {
        TextView t = new TextView(a);
        t.setText("Phone: " + Apps.get(a).all().size() + " apps");
        t.setBackgroundColor(Theme.of(a).ground);
        a.setContentView(t);
    }

    @Override public void onNewIntent() {}
    @Override public void onConfigurationChanged() {}
    @Override public boolean onBack() { return false; }
    @Override public void onDestroy() {}
}
