package com.hyperfluid.shell;

import android.content.Context;
import android.content.res.Configuration;
import android.graphics.Insets;
import android.graphics.drawable.GradientDrawable;
import android.text.Editable;
import android.text.InputType;
import android.text.TextWatcher;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.View;
import android.view.ViewConfiguration;
import android.view.ViewGroup;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.inputmethod.EditorInfo;
import android.widget.BaseAdapter;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.ListView;
import android.widget.TextView;
import java.util.List;

/** All apps over the frosted wallpaper, and the search field by the thumb. */
final class Drawer extends FrameLayout {
    interface Host {
        void open(Apps.App a, AppCell from);

        boolean menu(Apps.App a, AppCell from);

        void closeDrawer();
    }

    private final Theme t;
    private final Host host;
    private final Apps apps;
    private final ListView list;
    private final LinearLayout find;
    private final EditText field;
    private final ImageView clear;
    private final Cells cells = new Cells();
    private final boolean low;
    private final int slop;
    private List<Apps.App> found;
    private boolean searching;
    private int columns = 4;
    private float downX, downY;
    private boolean pulling;

    Drawer(Context c, Theme t, Host host) {
        super(c);
        this.t = t;
        this.host = host;
        apps = Apps.get(c);
        found = apps.all();
        slop = ViewConfiguration.get(c).getScaledTouchSlop();
        low = c.getResources().getConfiguration().screenHeightDp < 600;
        setBackground(Wallpaper.frosted(c, Wallpaper.PHONE));
        setClickable(true);

        list = new ListView(c);
        list.setDivider(null);
        list.setSelector(android.R.color.transparent);
        list.setCacheColorHint(0);
        list.setItemsCanFocus(true);
        list.setVerticalScrollBarEnabled(false);
        list.setOverScrollMode(OVER_SCROLL_NEVER);
        list.setPadding(0, t.dp(low ? 8 : 32), 0, t.dp(12));
        list.setClipToPadding(false);
        list.setAdapter(cells);
        addView(list);

        find = new LinearLayout(c);
        find.setGravity(Gravity.CENTER_VERTICAL);
        find.setPadding(t.dp(18), 0, t.dp(4), 0);
        ImageView glass = new ImageView(c);
        glass.setImageDrawable(Icons.line(c, R.drawable.ic_search, t.ink, t.dp(20)));
        find.addView(glass, t.dp(20), t.dp(20));
        field = new EditText(c);
        field.setBackground(null);
        field.setPadding(t.dp(12), 0, t.dp(8), 0);
        field.setHint("Search apps");
        field.setTextSize(0, t.sp(16));
        field.setTypeface(Theme.weight(400));
        field.setTextColor(t.ink);
        field.setHintTextColor(t.ink2);
        field.setHighlightColor(t.tint);
        field.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS);
        field.setImeOptions(EditorInfo.IME_ACTION_GO | EditorInfo.IME_FLAG_NO_EXTRACT_UI | EditorInfo.IME_FLAG_NO_FULLSCREEN);
        GradientDrawable caret = new GradientDrawable();
        caret.setColor(t.accent);
        caret.setSize(t.dp(2), 0);
        field.setTextCursorDrawable(caret);
        field.setOnEditorActionListener((v, action, e) -> openFirst());
        field.addTextChangedListener(new Typed());
        find.addView(field, new LinearLayout.LayoutParams(0, LayoutParams.MATCH_PARENT, 1));
        clear = new ImageView(c);
        clear.setImageDrawable(Icons.line(c, R.drawable.ic_close, t.ink2, t.dp(20)));
        clear.setScaleType(ImageView.ScaleType.CENTER);
        clear.setContentDescription("Clear the search");
        clear.setVisibility(GONE);
        clear.setOnClickListener(v -> field.setText(""));
        find.addView(clear, t.dp(48), t.dp(48));
        GradientDrawable pill = new GradientDrawable();
        pill.setColor(t.raised);
        pill.setCornerRadius(t.dp(26));
        find.setBackground(pill);
        addView(find);
        setInsets(Insets.NONE, 0);
    }

    private final class Typed implements TextWatcher {
        @Override public void beforeTextChanged(CharSequence s, int a, int b, int c) {}
        @Override public void onTextChanged(CharSequence s, int a, int b, int c) {}

        @Override
        public void afterTextChanged(Editable s) {
            clear.setVisibility(s.length() > 0 ? VISIBLE : GONE);
            refresh();
            list.setSelection(0);
        }
    }

    /** {@code ime}: how high the keyboard on the screen reaches. */
    void setInsets(Insets bars, int ime) {
        int foot = Math.max(bars.bottom, ime), high = Math.max(t.dp(52), Math.round(t.sp(36)));
        LayoutParams p = new LayoutParams(LayoutParams.MATCH_PARENT, high, Gravity.BOTTOM);
        p.setMargins(bars.left + t.dp(16), 0, bars.right + t.dp(16), foot + t.dp(12));
        find.setLayoutParams(p);
        p = new LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT);
        p.setMargins(bars.left, bars.top, bars.right, foot + high + t.dp(24));
        list.setLayoutParams(p);
        float across = getResources().getConfiguration().screenWidthDp - 40;
        int n = Math.max(4, (int) (across / 92));
        if (n != columns) {
            columns = n;
            cells.notifyDataSetChanged();
        }
    }

    /** The installed apps or what is searched for changed. */
    void refresh() {
        String q = query();
        searching = !q.trim().isEmpty();
        found = searching ? apps.search(q) : apps.all();
        cells.notifyDataSetChanged();
    }

    String query() {
        return field.getText().toString();
    }

    void setQuery(String q) {
        if (q.equals(query())) return;
        field.setText(q);
        field.setSelection(q.length());
    }

    int position() {
        return list.getFirstVisiblePosition();
    }

    void setPosition(int p) {
        list.setSelection(p);
    }

    boolean typing() {
        return field.isFocused();
    }

    /** Ready to type, if there are keys; without them the keyboard would cover the apps. */
    void focus(boolean always) {
        if (always || getResources().getConfiguration().keyboard == Configuration.KEYBOARD_QWERTY) field.requestFocus();
    }

    void leave() {
        WindowInsetsController w = field.getWindowInsetsController();
        if (w != null) w.hide(WindowInsets.Type.ime());
        field.clearFocus();
    }

    /** Enter: opens the first result. */
    boolean openFirst() {
        if (!searching) return false;
        if (!found.isEmpty()) {
            View v = list.getChildAt(-list.getFirstVisiblePosition());
            AppCell from = v == null ? null : v.findViewWithTag(found.get(0));
            host.open(found.get(0), from);
        }
        return true;
    }

    // Pulling the list down from its top closes it.

    @Override
    public boolean onInterceptTouchEvent(MotionEvent e) {
        if (e.getActionMasked() == MotionEvent.ACTION_DOWN) {
            downX = e.getX();
            downY = e.getY();
            pulling = false;
        }
        float dy = e.getY() - downY;
        pulling = e.getActionMasked() == MotionEvent.ACTION_MOVE && dy > slop && dy > Math.abs(e.getX() - downX)
            && !list.canScrollVertically(-1);
        return pulling;
    }

    @Override
    public boolean onTouchEvent(MotionEvent e) {
        if (pulling && e.getActionMasked() == MotionEvent.ACTION_MOVE && e.getY() - downY >= t.dp(48)) {
            pulling = false;
            host.closeDrawer();
        }
        return true;
    }

    /** Rows of apps; or what was found, on one card that is drawn in slices. */
    private final class Cells extends BaseAdapter {
        private static final int GRID = 0, RESULT = 1, NONE = 2;

        private int rows() {
            return searching ? Math.max(found.size(), 1) : (found.size() + columns - 1) / columns;
        }

        @Override public int getCount() { return rows(); }
        @Override public Object getItem(int i) { return null; }
        @Override public long getItemId(int i) { return i; }
        @Override public int getViewTypeCount() { return 3; }
        @Override public boolean areAllItemsEnabled() { return false; }
        @Override public boolean isEnabled(int i) { return false; }

        @Override
        public int getItemViewType(int i) {
            return !searching ? GRID : found.isEmpty() ? NONE : RESULT;
        }

        @Override
        public View getView(int i, View old, ViewGroup parent) {
            int type = getItemViewType(i);
            FrameLayout outer = (FrameLayout) old;
            LinearLayout slice = outer == null ? null : (LinearLayout) outer.getChildAt(0);
            if (slice == null || type == GRID && slice.getChildCount() != columns) {
                outer = new FrameLayout(getContext());
                outer.setPadding(t.dp(12), 0, t.dp(12), 0);
                slice = new LinearLayout(getContext());
                slice.setOrientation(type == GRID ? LinearLayout.HORIZONTAL : LinearLayout.VERTICAL);
                if (type == NONE) none(slice);
                else for (int n = type == GRID ? columns : 1; n > 0; n--) slice.addView(cell(type), across(type));
                outer.addView(slice);
            }
            boolean top = i == 0, end = i == rows() - 1;
            if (type == GRID) {
                slice.setPadding(t.dp(4), 0, t.dp(4), t.dp(24));
            } else {
                float r = t.dp(26), a = top ? r : 0, b = end ? r : 0;
                GradientDrawable back = new GradientDrawable();
                back.setColor(t.raised);
                back.setCornerRadii(new float[] {a, a, a, a, b, b, b, b});
                slice.setBackground(back);
                slice.setPadding(t.dp(8), top ? t.dp(8) : 0, t.dp(8), end ? t.dp(8) : 0);
            }
            if (type == RESULT) fill((AppCell) slice.getChildAt(0), i, t.dp(40));
            for (int n = 0; type == GRID && n < columns; n++) fill((AppCell) slice.getChildAt(n), i * columns + n, t.dp(56));
            return outer;
        }

        private LinearLayout.LayoutParams across(int type) {
            return type == GRID ? new LinearLayout.LayoutParams(0, LayoutParams.WRAP_CONTENT, 1)
                : new LinearLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT);
        }

        private AppCell cell(int type) {
            AppCell c = new AppCell(getContext(), t, type == GRID ? AppCell.Kind.GRID : AppCell.Kind.ROW, t.dp(type == GRID ? 56 : 40), t.ink);
            c.setOnClickListener(v -> host.open((Apps.App) v.getTag(), (AppCell) v));
            c.setOnLongClickListener(v -> host.menu((Apps.App) v.getTag(), (AppCell) v));
            return c;
        }

        private void fill(AppCell c, int n, int size) {
            c.setVisibility(n < found.size() ? VISIBLE : INVISIBLE);
            if (n >= found.size()) return;
            Apps.App a = found.get(n);
            c.setTag(a);
            c.setFirst(searching && n == 0);
            c.show(Icons.app(getContext(), a, size), a.label);
        }

        private void none(LinearLayout in) {
            TextView a = text("No app with that name", 18, 24, 500, t.ink), b = text("Check the spelling, or clear the search.", 14, 20, 400, t.ink2);
            a.setPadding(t.dp(16), t.dp(24), t.dp(16), t.dp(6));
            b.setPadding(t.dp(16), 0, t.dp(16), t.dp(24));
            in.addView(a);
            in.addView(b);
        }

        private TextView text(String s, float size, float line, int weight, int color) {
            TextView v = new TextView(getContext());
            v.setText(s);
            v.setTextSize(0, t.sp(size));
            v.setLineHeight(Math.round(t.sp(line)));
            v.setTypeface(Theme.weight(weight));
            v.setTextColor(color);
            return v;
        }
    }
}
