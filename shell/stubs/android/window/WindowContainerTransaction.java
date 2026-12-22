package android.window;

import android.graphics.Rect;

public final class WindowContainerTransaction {
    public WindowContainerTransaction reorder(WindowContainerToken t, boolean onTop) { return this; }
    public WindowContainerTransaction setBounds(WindowContainerToken t, Rect r) { return this; }
    public WindowContainerTransaction setWindowingMode(WindowContainerToken t, int mode) { return this; }
}
