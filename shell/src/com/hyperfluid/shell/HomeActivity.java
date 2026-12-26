package com.hyperfluid.shell;

import android.app.Activity;
import android.app.WallpaperManager;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.res.Configuration;
import android.os.Build;
import android.os.Bundle;
import android.provider.Settings;
import android.util.Log;
import android.view.KeyEvent;
import android.view.MotionEvent;
import java.io.IOException;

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
        callItself();
        followTurns();
        ownWallpaper();
        if (desktop(this)) evenPointer();
        Pc.start(this);
        screen = desktop(this) ? new DesktopHome(this) : new PhoneHome(this);
    }

    /**
     * The PC's mouse is a real one's steps to Android, which makes more of
     * fast ones: then its pointer isn't where the PC's is. HyperFluid counts
     * on this being off (set_gain in input.rs).
     */
    private void evenPointer() {
        if (Build.VERSION.SDK_INT < 37) return;
        try {
            Settings.System.putInt(getContentResolver(), "mouse_pointer_acceleration_enabled", 0);
        } catch (RuntimeException e) {
            Log.w("HyperFluid", "the pointer stays uneven", e);
        }
    }

    /** The phone's name, in Settings and for other devices, is at first only its model's number. */
    private void callItself() {
        try {
            var all = getContentResolver();
            String now = Settings.Global.getString(all, Settings.Global.DEVICE_NAME);
            // (A name that the user gave stays.)
            if (Build.MODEL.equals("SM-S948B") && (now == null || now.equals(Build.MODEL))) Settings.Global.putString(all, Settings.Global.DEVICE_NAME, "Galaxy S26 Ultra");
        } catch (SecurityException e) {
            Log.w("HyperFluid", "can't name the phone", e);
        }
    }

    /** Once: our wallpaper instead of Google's, which can be there first. One that the user chose stays. */
    private void ownWallpaper() {
        var kept = getSharedPreferences("once", MODE_PRIVATE);
        if (kept.getBoolean("wallpaper", false)) return;
        var all = getSystemService(WallpaperManager.class);
        try (var chosen = all.getWallpaperFile(WallpaperManager.FLAG_SYSTEM)) {
            if (chosen == null && all.getWallpaperInfo() == null)
                WallpaperManager.class.getMethod("setWallpaperComponent", ComponentName.class).invoke(all, new ComponentName(this, SystemWallpaper.class));
            kept.edit().putBoolean("wallpaper", true).apply();
        } catch (IOException | ReflectiveOperationException | RuntimeException e) {
            Log.w("HyperFluid", "can't set the wallpaper", e);
        }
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
