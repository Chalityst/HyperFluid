package com.hyperfluid.shell;

import android.app.Activity;
import android.os.Bundle;
import android.widget.TextView;

public class HomeActivity extends Activity {
    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        TextView t = new TextView(this);
        t.setText("HyperFluid shell");
        t.setTextSize(28);
        t.setPadding(80, 300, 0, 0);
        t.setBackgroundColor(0xff1f6b66);
        setContentView(t);
    }
}
