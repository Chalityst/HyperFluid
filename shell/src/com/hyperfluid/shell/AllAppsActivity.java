package com.hyperfluid.shell;

import android.app.Activity;
import android.os.Bundle;

/** No screen of its own: passes on Android's "all apps" (the Meta key). */
public class AllAppsActivity extends Activity {
    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        if (DesktopHome.shown != null) DesktopHome.shown.toggleStart();
        finish();
    }
}
