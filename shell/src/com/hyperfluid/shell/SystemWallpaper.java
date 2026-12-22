package com.hyperfluid.shell;

import android.app.WallpaperColors;
import android.content.res.Configuration;
import android.graphics.Canvas;
import android.graphics.drawable.Drawable;
import android.service.wallpaper.WallpaperService;
import android.view.SurfaceHolder;

/**
 * {@link Wallpaper} as Android's own, for where home isn't what is behind: the
 * lock screen, and Android 17's windows. Drawn once per size and theme.
 */
public class SystemWallpaper extends WallpaperService {
    private Picture last;

    @Override
    public Engine onCreateEngine() {
        return last = new Picture();
    }

    @Override
    public void onConfigurationChanged(Configuration c) {
        super.onConfigurationChanged(c);
        if (last != null) last.draw(); // (light or dark)
    }

    private final class Picture extends Engine {
        @Override
        public void onSurfaceRedrawNeeded(SurfaceHolder h) {
            draw();
        }

        @Override
        public void onVisibilityChanged(boolean visible) {
            if (visible) draw();
        }

        /** (None: the theme's colours are ours, not worked out from the picture.) */
        @Override
        public WallpaperColors onComputeColors() {
            return null;
        }

        @Override
        public void onDestroy() {
            if (last == this) last = null;
        }

        private boolean dark, drawn;
        private int width, height;

        void draw() {
            SurfaceHolder h = getSurfaceHolder();
            if (!h.getSurface().isValid()) return;
            boolean night = Theme.of(SystemWallpaper.this).dark;
            int w = h.getSurfaceFrame().width(), t = h.getSurfaceFrame().height();
            if (drawn && night == dark && w == width && t == height) return;
            Canvas c = h.lockCanvas();
            if (c == null) return;
            try {
                Drawable d = new Wallpaper(SystemWallpaper.this, HomeActivity.desktop(SystemWallpaper.this) ? Wallpaper.DESKTOP : Wallpaper.PHONE);
                d.setBounds(0, 0, c.getWidth(), c.getHeight());
                d.draw(c);
            } finally {
                h.unlockCanvasAndPost(c);
            }
            drawn = true;
            dark = night;
            width = w;
            height = t;
        }

        @Override
        public void onSurfaceDestroyed(SurfaceHolder h) {
            drawn = false;
        }
    }
}
