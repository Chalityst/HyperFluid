//! The phone HyperFluid presents: its name and its screen.
//!
//! `HF_DEVICE` picks the profile: `s26ultra` (the default) or `generic` (the
//! image's own identity on a 720x1280 screen). `HF_SCREEN=<w>x<h>@<dpi>`
//! sets another screen. `HF_MODE=desktop` (default `phone`) turns it into a
//! desktop: a 1920x1080 landscape screen with apps in windows (see
//! [`crate::desktop`]). A profile names the model; the build fingerprint
//! and device codename stay the image's own, since that is the software
//! that runs.

use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Device {
    /// Brand, manufacturer (as Android reports them) and model; empty for
    /// the image's own.
    pub brand: &'static str,
    pub model: &'static str,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    /// Apps open in windows.
    pub desktop: bool,
}

const GENERIC: Device = Device { brand: "", model: "", width: 720, height: 1280, dpi: 320, desktop: false };

/// Samsung Galaxy S26 Ultra: a 6.9" 1440x3120 panel, here at 1080x2340 (the
/// same shape and layout with 56% of the pixels; the panel's own size is
/// `HF_SCREEN=1440x3120@560`).
const S26_ULTRA: Device = Device { brand: "samsung", model: "SM-S948B", width: 1080, height: 2340, dpi: 420, desktop: false };

pub fn current() -> &'static Device {
    static D: OnceLock<Device> = OnceLock::new();
    D.get_or_init(|| {
        let var = |k: &str| std::env::var(k).ok();
        let (name, screen, mode) = (var("HF_DEVICE"), var("HF_SCREEN"), var("HF_MODE"));
        choose(name.as_deref(), screen.as_deref(), mode.as_deref()).unwrap_or_else(|e| {
            eprintln!("[device] {e}; using the default");
            // (A bad screen size changes nothing else.)
            choose(name.as_deref(), None, mode.as_deref()).unwrap_or(S26_ULTRA)
        })
    })
}

fn choose(name: Option<&str>, screen: Option<&str>, mode: Option<&str>) -> Result<Device, String> {
    let mut d = match name {
        None | Some("s26ultra") => S26_ULTRA,
        Some("generic") => GENERIC,
        Some(n) => return Err(format!("no device profile {n:?} (s26ultra, generic)")),
    };
    match mode {
        None | Some("phone") => {}
        Some("desktop") => d = Device { width: 1920, height: 1080, dpi: 160, desktop: true, ..d },
        Some(m) => return Err(format!("no mode {m:?} (phone, desktop)")),
    }
    if let Some(s) = screen {
        let parse = || {
            let (size, dpi) = s.split_once('@')?;
            let (w, h) = size.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?, dpi.parse().ok()?))
        };
        (d.width, d.height, d.dpi) = parse()
            .filter(|&(w, h, dpi)| (320..=4096).contains(&w) && (320..=4096).contains(&h) && (120..=640).contains(&dpi))
            .ok_or_else(|| format!("HF_SCREEN={s:?} is not <w>x<h>@<dpi> (320 to 4096 pixels, 120 to 640 dpi)"))?;
    }
    Ok(d)
}

impl Device {
    /// The host window's inner size at first, on a `w`x`h` desktop: the
    /// screen's shape. A phone is at most three quarters as high as the
    /// desktop; a desktop screen gets most of it, up to its real size.
    pub fn window_size(&self, w: u32, h: u32) -> (u32, u32) {
        if self.desktop {
            let k = (w as f64 * 0.85 / self.width as f64).min(h as f64 * 0.85 / self.height as f64).min(1.0);
            return ((self.width as f64 * k) as u32, (self.height as f64 * k) as u32);
        }
        let h = (self.height / 2).min(h * 3 / 4);
        (self.width * h / self.height, h)
    }

    /// Lines for the ODM partition's build.prop, which init loads last.
    /// `fingerprint` is the image's: init would otherwise build one out of
    /// the new brand and the image's version, which no build has.
    pub fn props(&self, fingerprint: Option<&str>) -> String {
        let mut s = format!("ro.sf.lcd_density={}\n", self.dpi);
        if self.desktop {
            // After Android 14, apps open in windows only on a device with a
            // touchpad and a keyboard (a laptop), or when told so here.
            s += "persist.wm.debug.force_desktop_first_on_default_display_for_testing=true\n";
        }
        if !self.brand.is_empty() {
            for part in ["", "product.", "odm.", "vendor.", "system_ext.", "system."] {
                for (k, v) in [("brand", self.brand), ("manufacturer", self.brand), ("model", self.model)] {
                    s += &format!("ro.product.{part}{k}={v}\n");
                }
            }
            if let Some(f) = fingerprint {
                s += &format!("ro.build.fingerprint={f}\n");
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_and_screens() {
        let d = choose(None, None, None).unwrap();
        assert_eq!((d.model, d.width, d.height), ("SM-S948B", 1080, 2340));
        let p = d.props(Some("a/b/c:14/x/1:user/keys"));
        assert!(p.contains("ro.product.model=SM-S948B\n") && p.contains("ro.product.product.brand=samsung\n"));
        assert!(p.contains("ro.build.fingerprint=a/b/c:14/x/1:user/keys\n") && p.contains("ro.sf.lcd_density=420\n"));
        let d = choose(None, Some("1440x3120@560"), None).unwrap();
        assert_eq!((d.model, d.width, d.height, d.dpi), ("SM-S948B", 1440, 3120, 560));
        let g = choose(Some("generic"), None, None).unwrap();
        assert_eq!(g.props(None), "ro.sf.lcd_density=320\n");
        for bad in ["1440x3120", "0x0@320", "x@", "99999x1@320"] {
            assert!(choose(None, Some(bad), None).is_err(), "{bad}");
        }
        assert!(choose(Some("s99"), None, None).is_err());
    }

    #[test]
    fn desktop_mode() {
        assert_eq!(choose(None, None, Some("phone")), choose(None, None, None));
        let d = choose(None, None, Some("desktop")).unwrap();
        assert_eq!((d.model, d.width, d.height, d.dpi, d.desktop), ("SM-S948B", 1920, 1080, 160, true));
        let e = choose(Some("generic"), Some("2560x1440@200"), Some("desktop")).unwrap();
        assert_eq!((e.model, e.width, e.height, e.dpi, e.desktop), ("", 2560, 1440, 200, true));
        assert!(choose(None, None, Some("tv")).is_err());
        // The window: in the screen's shape, and on the desktop whole.
        assert_eq!(d.window_size(1920, 1080), (1632, 918));
        assert_eq!(d.window_size(1024, 1080), (870, 489));
        assert_eq!(d.window_size(3840, 2160), (1920, 1080));
        assert_eq!(choose(None, None, None).unwrap().window_size(1920, 1080), (373, 810));
    }
}
