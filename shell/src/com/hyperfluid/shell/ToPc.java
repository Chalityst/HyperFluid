package com.hyperfluid.shell;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.ContentResolver;
import android.content.Context;
import android.content.Intent;
import android.database.Cursor;
import android.net.Uri;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.provider.OpenableColumns;
import android.util.Log;
import android.widget.Toast;
import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/** "Send to PC", where Android offers places to share to. */
public final class ToPc extends Activity {
    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        Intent i = getIntent();
        List<Uri> uris = new ArrayList<>();
        if (Intent.ACTION_SEND_MULTIPLE.equals(i.getAction())) {
            List<Uri> all = i.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri.class);
            if (all != null) uris.addAll(all);
        } else {
            uris.add(i.getParcelableExtra(Intent.EXTRA_STREAM, Uri.class));
        }
        // (Only what another app hands over, never a path of our own choosing.)
        uris.removeIf(u -> u == null || !ContentResolver.SCHEME_CONTENT.equals(u.getScheme()));
        CharSequence text = i.getCharSequenceExtra(Intent.EXTRA_TEXT);
        int n = uris.isEmpty() && text != null ? 1 : uris.size();
        if (n == 0 || !Pc.there()) {
            Toast.makeText(this, n == 0 ? "There is nothing to send" : "This phone can't reach the PC", Toast.LENGTH_LONG).show();
            finish();
            return;
        }
        String what = !uris.isEmpty() ? n == 1 ? "\u201c" + name(uris.get(0)) + "\u201d" : n + " files" : "this text";
        // (Any app can open this page, so it asks.)
        new AlertDialog.Builder(this).setTitle("Send to PC").setMessage("Send " + what + " to Downloads on your PC?")
                .setNegativeButton("Cancel", null)
                .setPositiveButton("Send", (d, w) -> send(uris, text))
                .setOnDismissListener(d -> finish()).show();
    }

    private void send(List<Uri> uris, CharSequence text) {
        // Opened now: the permission to read them goes when this page does.
        Map<InputStream, String> files = new LinkedHashMap<>();
        int lost = 0;
        for (Uri u : uris) {
            try {
                InputStream s = getContentResolver().openInputStream(u);
                if (s != null) files.put(s, name(u));
                else lost++;
            } catch (IOException | RuntimeException e) {
                Log.w("HyperFluid", "can't read a shared file", e);
                lost++;
            }
        }
        if (uris.isEmpty()) files.put(new ByteArrayInputStream(text.toString().getBytes(StandardCharsets.UTF_8)), "Text.txt");
        Context app = getApplicationContext();
        int unread = lost;
        new Thread(() -> {
            int bad = unread;
            for (Map.Entry<InputStream, String> f : files.entrySet()) {
                try {
                    Pc.give(f.getValue(), f.getKey());
                } catch (IOException | RuntimeException e) {
                    Log.w("HyperFluid", "can't send to the PC", e);
                    bad++;
                }
            }
            String said = bad == 0 ? "Sent to the PC" : bad + " could not be sent to the PC";
            new Handler(Looper.getMainLooper()).post(() -> Toast.makeText(app, said, Toast.LENGTH_LONG).show());
        }, "to-pc").start();
    }

    private String name(Uri u) {
        try (Cursor c = getContentResolver().query(u, new String[] {OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (c != null && c.moveToFirst() && c.getString(0) != null) return c.getString(0);
        } catch (RuntimeException e) {
            Log.w("HyperFluid", "a shared file has no name", e);
        }
        return u.getLastPathSegment() != null ? u.getLastPathSegment() : "File";
    }
}
