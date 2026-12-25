package com.hyperfluid.shell;

import android.os.Handler;
import android.os.Looper;
import android.view.MotionEvent;
import java.util.LinkedHashSet;
import java.util.Set;

/**
 * Whether something here is being pressed. Replacing a view under a finger
 * loses the tap, and Android tells of changed apps many times after a start:
 * what replaces views waits here until the finger is up.
 */
final class Finger {
    private static final Handler HANDLER = new Handler(Looper.getMainLooper());
    private static final Set<Runnable> WAITING = new LinkedHashSet<>();
    private static boolean down;

    private Finger() {}

    /** A window's touch event, after its views had it. */
    static void moved(MotionEvent e) {
        int what = e.getActionMasked();
        if (what == MotionEvent.ACTION_DOWN) down = true;
        if (what != MotionEvent.ACTION_UP && what != MotionEvent.ACTION_CANCEL) return;
        down = false;
        // (Views have posted their click by now, so it comes first.)
        for (Runnable r : WAITING) HANDLER.post(r);
        WAITING.clear();
    }

    /** Runs it now, or once when the finger is up, however often asked. */
    static void whenUp(Runnable r) {
        if (down) WAITING.add(r);
        else r.run();
    }
}
