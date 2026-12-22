package android.app;

import java.util.List;

public class ActivityTaskManager {
    public static ActivityTaskManager getInstance() { return null; }
    public List<ActivityManager.RunningTaskInfo> getTasks(int max) { return null; }
    public void registerTaskStackListener(TaskStackListener l) {}
    public void unregisterTaskStackListener(TaskStackListener l) {}
    public boolean removeTask(int task) { return false; }
}
