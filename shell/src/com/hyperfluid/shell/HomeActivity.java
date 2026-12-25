package com.hyperfluid.shell;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.content.res.Configuration;
import android.os.Bundle;
import android.provider.Settings;
import android.util.Log;
import android.view.KeyEvent;
import android.view.MotionEvent;

/** Android's home screen: the phone's or the desktop's. */
public class HomeActivity extends Activity {
    /** One of the two home screens. */
    interface Screen {
        void onNewIntent();

        void onConfigurationChanged();

        /** True if it used the press. */
        boolean onBack();

        void onDestroy();

        /** Something covers the whole screen now. */
        default void onStop() {}

        /** A key, before anything else gets it. True if used. */
        default boolean onKey(KeyEvent e) { return false; }
    }

    private Screen screen;
    private final Runnable changed = () -> {
        if (!isDestroyed()) screen.onConfigurationChanged();
    };

    /** Whether apps open in windows (HF_MODE=desktop). */
    static boolean desktop(Context c) {
        return c.getPackageManager().hasSystemFeature("android.software.freeform_window_management");
    }

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        bluetoothOff();
        followTurns();
        Pc.start(this);
        screen = desktop(this) ? new DesktopHome(this) : new PhoneHome(this);
    }

    /** Once: turn the picture when the phone is turned. (Whoever switches that off later keeps it so.) */
    private void followTurns() {
        var kept = getSharedPreferences("once", MODE_PRIVATE);
        if (!Pc.there() || kept.getBoolean("turns", false)) return;
        try {
            Settings.System.putInt(getContentResolver(), Settings.System.ACCELEROMETER_ROTATION, 1);
            kept.edit().putBoolean("turns", true).apply();
        } catch (SecurityException e) {
            Log.w("HyperFluid", "can't let the screen turn", e);
        }
    }

    /**
     * On a phone with a real Linux kernel there is no Bluetooth chip, and
     * Android would look for one every second. From the next start on it
     * finds Bluetooth switched off, and leaves it alone.
     */
    private void bluetoothOff() {
        if (!getPackageManager().hasSystemFeature("com.hyperfluid.bluetooth_off")) return;
        try {
            if (Settings.Global.getInt(getContentResolver(), "bluetooth_on", 0) != 0) Settings.Global.putInt(getContentResolver(), "bluetooth_on", 0);
        } catch (SecurityException e) {
            Log.w("HyperFluid", "can't switch Bluetooth off", e);
        }
    }

    @Override
    protected void onNewIntent(Intent i) {
        super.onNewIntent(i);
        screen.onNewIntent();
    }

    @Override
    public void onConfigurationChanged(Configuration c) {
        super.onConfigurationChanged(c);
        Finger.whenUp(changed);
    }

    @Override
    @SuppressWarnings("deprecation")
    public void onBackPressed() {
        screen.onBack(); // (home is where back ends)
    }

    @Override
    public boolean dispatchKeyEvent(KeyEvent e) {
        return screen.onKey(e) || super.dispatchKeyEvent(e);
    }

    @Override
    public boolean dispatchTouchEvent(MotionEvent e) {
        boolean used = super.dispatchTouchEvent(e);
        Finger.moved(e);
        return used;
    }

    @Override
    protected void onStop() {
        screen.onStop();
        super.onStop();
    }

    @Override
    protected void onDestroy() {
        screen.onDestroy();
        super.onDestroy();
    }
}
