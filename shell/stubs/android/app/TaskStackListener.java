package android.app;

public abstract class TaskStackListener {
    public void onTaskStackChanged() {}
    public void onTaskFocusChanged(int task, boolean focused) {}
    public void onTaskMovedToFront(ActivityManager.RunningTaskInfo t) {}
    public void onTaskMovedToBack(ActivityManager.RunningTaskInfo t) {}
    public void onTaskRemoved(int task) {}
}
