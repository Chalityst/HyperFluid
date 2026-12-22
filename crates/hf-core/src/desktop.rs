//! Desktop mode (`HF_MODE=desktop`): apps open as movable, resizable
//! windows on a landscape screen.
//!
//! Android 14 has all of it built in, and decides from two read-only files
//! that phones don't ship. HyperFluid shows its own versions of them to the
//! guest (see `Vfs::overlay`); the image stays as it is:
//!
//! - `/vendor/etc/display_settings.xml`: the window manager
//!   (`DisplayWindowSettingsProvider`) reads each display's windowing mode
//!   there, unless `/product/etc/display_settings.xml` exists. No property
//!   or script picks between the image's variants of the file.
//! - a permissions file with the freeform feature, without which the window
//!   manager turns windowing mode 5 back into full screen. With it SystemUI
//!   also gives each window a caption (`CaptionWindowDecorViewModel`: move,
//!   back, minimize, maximize, close). The `persist.wm.debug.desktop_mode*`
//!   properties stay unset: they are for another, unfinished design where
//!   apps open full screen first.
//!
//! The launcher shows its taskbar by itself on a screen this wide.

use std::path::Path;

/// As the image's own `display_settings_freeform.xml`: windowing mode 5 is
/// freeform; the display never rotates to suit an app. Displays go by port
/// (identifier 1), and the built-in one is on port 0.
const DISPLAY_SETTINGS: &str = r#"<?xml version='1.0' encoding='utf-8' standalone='yes' ?>
<display-settings>
<config identifier="1" />
<display name="port:0" windowingMode="5" fixedToUserRotation="2" />
</display-settings>
"#;

const FREEFORM_FEATURE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<permissions>
    <feature name="android.software.freeform_window_management" />
</permissions>
"#;

/// Whole files shown to the guest in place of, or besides, the image's.
/// Each is on a read-only partition, in a directory the image has.
pub const FILES: &[(&str, &str)] = &[
    ("/vendor/etc/display_settings.xml", DISPLAY_SETTINGS),
    ("/vendor/etc/permissions/android.software.freeform_window_management.xml", FREEFORM_FEATURE),
];

/// Lines for the end of the product partition's build.prop, which init
/// loads after all others.
pub const PRODUCT_PROPS: &str = "# HyperFluid desktop mode.\nro.build.characteristics=tablet,emulator\n";

/// The mode of the last boot, in the root directory (hidden from the guest;
/// no file: phone).
pub const MODE_FILE: &str = ".hfmode";

/// Android is about to boot from `root` in this mode. The package manager
/// keeps parsed packages in a directory named after the build, and what it
/// parsed depends on the device's features. After a change of mode, rename
/// that directory: the package manager removes caches it doesn't know
/// ("Destroying unknown cache") and parses again.
pub fn booting(root: &Path, desktop: bool) {
    let mode = if desktop { "desktop" } else { "phone" };
    let file = root.join(MODE_FILE);
    let last = std::fs::read_to_string(&file).unwrap_or_else(|_| "phone".into());
    if last.trim() == mode {
        return;
    }
    let caches = std::fs::read_dir(root.join("data/system/package_cache")).into_iter().flatten().flatten();
    for c in caches.filter(|c| !c.file_name().to_string_lossy().ends_with(".old")) {
        let mut old = c.path().into_os_string();
        old.push(".old");
        let _ = std::fs::remove_dir_all(&old); // (left by a boot cut short)
        if let Err(e) = std::fs::rename(c.path(), &old) {
            // (Not recorded, so the next boot tries again.)
            eprintln!("[device] can't retire the package cache {}: {e}", c.path().display());
            return;
        }
    }
    eprintln!("[device] {mode} mode (last boot: {}): packages are parsed again", last.trim());
    if let Err(e) = std::fs::write(&file, mode) {
        eprintln!("[device] can't write {}: {e}", file.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_of_mode_retires_the_package_cache() {
        let root = std::env::temp_dir().join(format!("hfmode-test-{}", std::process::id()));
        let cache = root.join("data/system/package_cache");
        std::fs::create_dir_all(cache.join("abc")).unwrap();
        std::fs::write(cache.join("abc/app"), "x").unwrap();
        booting(&root, false); // as before there were modes
        assert!(cache.join("abc/app").exists() && !root.join(MODE_FILE).exists());
        booting(&root, true);
        assert!(!cache.join("abc").exists() && cache.join("abc.old/app").exists());
        // (Android made its cache for this mode.)
        std::fs::remove_dir_all(cache.join("abc.old")).unwrap();
        std::fs::create_dir(cache.join("abc")).unwrap();
        booting(&root, true);
        assert!(cache.join("abc").exists());
        booting(&root, false);
        assert!(!cache.join("abc").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
