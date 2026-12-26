package com.hyperfluid.shell;

import android.content.Context;
import android.graphics.Rect;
import android.graphics.drawable.GradientDrawable;
import android.text.Editable;
import android.text.InputType;
import android.text.TextWatcher;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.View;
import android.view.WindowManager;
import android.view.inputmethod.EditorInfo;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.GridLayout;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import java.util.ArrayList;
import java.util.List;

/** All apps and their search, above the apps button. */
final class StartPanel extends LinearLayout {
    private static final int COLUMNS = 6, WIDTH = 720, HEIGHT = 640, PAD = 24;
    private final DesktopHome desk;
    private final Theme theme;
    private final EditText field;
    private final ScrollView scroll;
    private final List<Tile> tiles = new ArrayList<>();
    private int columns, at;

    StartPanel(Context c, DesktopHome d) {
        super(c);
        desk = d;
        theme = Theme.of(c);
        setOrientation(VERTICAL);
        setBackground(Popup.card(theme, 26));
        int pad = theme.dp(PAD);

        LinearLayout find = new LinearLayout(c);
        find.setGravity(Gravity.CENTER_VERTICAL);
        find.setPadding(theme.dp(18), 0, theme.dp(18), 0);
        GradientDrawable g = new GradientDrawable();
        g.setColor(theme.sunken);
        g.setCornerRadius(theme.dp(24));
        find.setBackground(g);
        View glass = new View(c);
        glass.setBackground(Icons.line(c, R.drawable.ic_search, theme.ink2, 0));
        find.addView(glass, new LayoutParams(theme.dp(20), theme.dp(20)));
        field = new EditText(c);
        field.setBackground(null);
        field.setSingleLine();
        field.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS);
        field.setImeOptions(EditorInfo.IME_ACTION_GO | EditorInfo.IME_FLAG_NO_EXTRACT_UI);
        field.setHint("Search apps");
        field.setHintTextColor(theme.ink2);
        field.setTextColor(theme.ink);
        field.setTextSize(16);
        field.setPadding(theme.dp(12), 0, 0, 0);
        find.addView(field, new LayoutParams(0, -1, 1));
        LayoutParams p = new LayoutParams(-1, theme.dp(48));
        p.setMargins(pad, pad, pad, 0);
        addView(find, p);

        scroll = new ScrollView(c);
        scroll.setPadding(pad, theme.dp(20), pad, theme.dp(8));
        scroll.setClipToPadding(false);
        addView(scroll, new LayoutParams(-1, 0, 1));

        LinearLayout foot = new LinearLayout(c);
        foot.setPadding(theme.dp(16), theme.dp(8), theme.dp(16), theme.dp(16));
        // (HyperFluid does both. A classic phone has no line to it.)
        boolean can = Pc.there();
        Tile phone = footer(R.drawable.ic_phone_mode, "Phone mode", can ? () -> desk.sure(R.drawable.ic_phone_mode, "Restart as a phone", () -> Pc.otherMode(c)) : null);
        Tile power = footer(R.drawable.ic_power, "Power", can ? () -> desk.sure(R.drawable.ic_power, "Turn off now", () -> Pc.powerOff(c)) : null);
        if (!can) {
            phone.setTooltipText("Not available here: start HyperFluid without desktop mode");
            power.setTooltipText("Not available here: close HyperFluid's window");
        }
        foot.addView(phone, new LayoutParams(-2, theme.dp(40)));
        foot.addView(new View(c), new LayoutParams(0, 1, 1));
        foot.addView(footer(R.drawable.ic_sliders, "Settings", desk::settings), new LayoutParams(-2, theme.dp(40)));
        foot.addView(power, new LayoutParams(-2, theme.dp(40)));
        addView(foot, new LayoutParams(-1, -2));

        field.addTextChangedListener(new TextWatcher() {
            @Override public void beforeTextChanged(CharSequence s, int a, int b, int n) {}
            @Override public void onTextChanged(CharSequence s, int a, int b, int n) {}
            @Override public void afterTextChanged(Editable e) { fill(); }
        });
        fill();
    }

    private Tile footer(int icon, String name, Runnable r) {
        Tile t = new Tile(getContext(), theme, false).icon(Icons.line(getContext(), icon, theme.ink, 0), 20).label(name);
        t.pad = theme.dp(12);
        t.setEnabled(r != null);
        return t.click(() -> {
            Popup.close();
            r.run();
        });
    }

    /** Every app in a grid, or the matches in rows. */
    private void fill() {
        String q = field.getText().toString().trim();
        List<Apps.App> apps = q.isEmpty() ? Apps.get(getContext()).all() : Apps.get(getContext()).search(q);
        scroll.removeAllViews();
        tiles.clear();
        columns = q.isEmpty() ? COLUMNS : 1;
        if (apps.isEmpty()) {
            TextView t = new TextView(getContext());
            t.setText(q.isEmpty() ? "No apps are installed." : "No app with that name. Check the spelling, or clear the search.");
            t.setTextColor(theme.ink2);
            t.setTextSize(15);
            t.setPadding(theme.dp(8), theme.dp(16), theme.dp(8), 0);
            scroll.addView(t);
            return;
        }
        GridLayout grid = new GridLayout(getContext());
        grid.setColumnCount(columns);
        boolean row = columns == 1;
        int size = row ? 36 : 52;
        for (Apps.App a : apps) {
            Tile t = new Tile(getContext(), theme, !row).icon(Icons.app(getContext(), a, theme.dp(size)), size).label(a.label);
            t.radius = theme.dp(18);
            if (row) {
                t.text(16, 500);
                t.pad = theme.dp(16);
                t.gap = theme.dp(16);
            }
            t.click(() -> {
                Popup.close();
                desk.windows.open(a, false);
            });
            t.menu = (x, y) -> desk.appMenu(a, x, y);
            GridLayout.LayoutParams p = new GridLayout.LayoutParams();
            p.width = theme.dp(WIDTH - 2 * PAD) / columns;
            p.height = theme.dp(row ? 56 : 96);
            p.bottomMargin = theme.dp(row ? 0 : 12);
            grid.addView(t, p);
            tiles.add(t);
        }
        scroll.addView(grid);
        scroll.scrollTo(0, 0);
        at = row ? 0 : -1;
        mark(true);
    }

    private void mark(boolean on) {
        if (at < 0 || at >= tiles.size()) return;
        Tile t = tiles.get(at);
        t.setSelected(on);
        if (on) t.requestRectangleOnScreen(new Rect(0, 0, t.getWidth(), t.getHeight()));
    }

    private boolean key(int code) {
        int step;
        switch (code) {
            case KeyEvent.KEYCODE_ENTER:
            case KeyEvent.KEYCODE_NUMPAD_ENTER:
                if (at >= 0 && at < tiles.size()) tiles.get(at).performClick();
                return true;
            case KeyEvent.KEYCODE_DPAD_DOWN: step = at < 0 ? 1 : columns; break;
            case KeyEvent.KEYCODE_DPAD_UP: step = -columns; break;
            case KeyEvent.KEYCODE_DPAD_RIGHT: if (columns == 1) return false; step = 1; break;
            case KeyEvent.KEYCODE_DPAD_LEFT: if (columns == 1) return false; step = -1; break;
            default: return false;
        }
        if (at + step >= 0 && at + step < tiles.size()) {
            mark(false);
            at += step;
            mark(true);
        }
        return true;
    }

    void show(Runnable closed) {
        int edge = theme.dp(8), room = getContext().getSystemService(WindowManager.class).getMaximumWindowMetrics().getBounds().height();
        FrameLayout.LayoutParams p = new FrameLayout.LayoutParams(theme.dp(WIDTH), Math.min(theme.dp(HEIGHT), room - theme.dp(Taskbar.HEIGHT) - 4 * edge), Gravity.BOTTOM | Gravity.LEFT);
        p.setMargins(edge, 0, 0, edge);
        Popup.show(getContext(), this, p, this::key, closed);
        field.requestFocus();
    }
}
