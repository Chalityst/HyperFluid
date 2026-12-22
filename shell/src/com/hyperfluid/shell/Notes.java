package com.hyperfluid.shell;

import android.service.notification.NotificationListenerService;
import android.service.notification.StatusBarNotification;

/** Counts the notifications, for the taskbar. (Allowed by shell/role; without it, none are counted.) */
public class Notes extends NotificationListenerService {
    static int count;
    static Runnable changed;

    private void look() {
        int n = 0;
        try {
            for (StatusBarNotification s : getActiveNotifications()) {
                if (s.isClearable() && (s.getNotification().flags & android.app.Notification.FLAG_GROUP_SUMMARY) == 0) n++;
            }
        } catch (RuntimeException e) {
            return; // (not connected any more)
        }
        if (n == count) return;
        count = n;
        if (changed != null) changed.run();
    }

    @Override public void onListenerConnected() { look(); }
    @Override public void onNotificationPosted(StatusBarNotification s) { look(); }
    @Override public void onNotificationRemoved(StatusBarNotification s) { look(); }
}
