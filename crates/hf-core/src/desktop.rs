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
//! Android 17 has that other design, finished, and opens apps in windows
//! once told that this is a desktop: by the resources in `shell/role/` and a
//! property (see `Device::props`).
//!
//! Without HyperFluid's shell, Android's launcher shows its taskbar by itself
//! on a screen this wide. With it, a resource overlay ([`ROLE_APK`]) names the
//! shell as the system's recents app, in place of that launcher.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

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

/// A file HyperFluid shows to the guest: a path on a read-only partition, in
/// a directory the image has.
#[derive(Clone, Copy)]
pub struct Own {
    pub path: &'static str,
    pub data: &'static [u8],
    /// (The package manager compares it with what it has cached.)
    pub mtime: u64,
}

/// The app that is HyperFluid's home screen (`shell/` in the repository),
/// presented as one of the system's.
pub const SHELL_APK: &str = "/system/priv-app/HyperFluidShell.apk";

/// A resource overlay (`shell/role/`), presented in desktop mode if it lies
/// beside the shell. It has no code: it sets the framework's
/// `config_recentsComponentName` to the shell. Android gives the app named
/// there the permissions a taskbar needs (manage tasks, draw above apps,
/// reserve its strip of the screen; protection level `recents`), and SystemUI
/// no longer starts the launcher's own taskbar.
pub const ROLE_APK: &str = "/product/overlay/HyperFluidDesktop.apk";
const ROLE_FILE: &str = "HyperFluidDesktop.apk";

/// A privileged app gets only the privileged permissions listed for it.
const SHELL_PERMISSIONS: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<permissions>
    <privapp-permissions package="com.hyperfluid.shell">
        <permission name="android.permission.REAL_GET_TASKS" />
        <permission name="android.permission.WRITE_SECURE_SETTINGS" />
        <permission name="android.permission.SET_TIME" />
        <permission name="android.permission.INSTALL_PACKAGES" />
        <permission name="android.permission.SET_WALLPAPER_COMPONENT" />
        <permission name="android.permission.READ_WALLPAPER_INTERNAL" />
        <permission name="android.permission.PACKAGE_USAGE_STATS" />
        <permission name="android.permission.START_ACTIVITIES_FROM_BACKGROUND" />
        <permission name="android.permission.STATUS_BAR" />
        <permission name="android.permission.MODIFY_DAY_NIGHT_MODE" />
    </privapp-permissions>
</permissions>
"#;

/// `eth1`'s service (see [`crate::inet`]) only starts on a device that has
/// this.
const WIRED: Own = Own {
    path: "/system/etc/permissions/android.hardware.ethernet.xml",
    data: b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<permissions>\n    <feature name=\"android.hardware.ethernet\" />\n</permissions>\n",
    mtime: 0,
};

/// What the image says the device has and this one doesn't: there is no NFC
/// chip and no modem, and Android's NFC and phone services would hang and
/// restart for ever looking for them.
const NOT_HERE: Own = Own {
    path: "/system/etc/sysconfig/hyperfluid.xml",
    data: br#"<?xml version="1.0" encoding="utf-8"?>
<config>
    <unavailable-feature name="android.hardware.nfc" />
    <unavailable-feature name="android.hardware.nfc.any" />
    <unavailable-feature name="android.hardware.nfc.hce" />
    <unavailable-feature name="android.hardware.nfc.hcef" />
    <unavailable-feature name="android.hardware.nfc.uicc" />
    <unavailable-feature name="android.hardware.nfc.ese" />
    <unavailable-feature name="com.nxp.mifare" />
    <unavailable-feature name="android.hardware.telephony" />
    <unavailable-feature name="android.hardware.telephony.calling" />
    <unavailable-feature name="android.hardware.telephony.carrierlock" />
    <unavailable-feature name="android.hardware.telephony.cdma" />
    <unavailable-feature name="android.hardware.telephony.data" />
    <unavailable-feature name="android.hardware.telephony.euicc" />
    <unavailable-feature name="android.hardware.telephony.euicc.mep" />
    <unavailable-feature name="android.hardware.telephony.gsm" />
    <unavailable-feature name="android.hardware.telephony.ims" />
    <unavailable-feature name="android.hardware.telephony.ims.singlereg" />
    <unavailable-feature name="android.hardware.telephony.mbms" />
    <unavailable-feature name="android.hardware.telephony.messaging" />
    <unavailable-feature name="android.hardware.telephony.radio.access" />
    <unavailable-feature name="android.hardware.telephony.subscription" />
</config>
"#,
    mtime: 0,
};

/// The files of this run: [`FILES`] in desktop mode, [`NOT_HERE`], the shell, from
/// `HF_SHELL` (a path; `0`: none) or beside the running program, and the
/// [`theme`]'s.
pub fn files(desktop: bool) -> &'static [Own] {
    let mut v: Vec<Own> = if desktop { FILES } else { &[] }.iter().map(|&(path, text)| Own { path, data: text.as_bytes(), mtime: 0 }).collect();
    v.push(NOT_HERE);
    if crate::inet::on() {
        v.push(WIRED);
    }
    if let Some(apk) = chosen("HF_SHELL", "HyperFluidShell.apk") {
        match std::fs::read(&apk) {
            Ok(data) => {
                v.push(Own { path: SHELL_APK, data: data.leak(), mtime: mtime(&apk) });
                v.push(Own { path: "/system/etc/permissions/privapp-permissions-hyperfluid.xml", data: SHELL_PERMISSIONS.as_bytes(), mtime: 0 });
                if let (true, Ok(data)) = (desktop, std::fs::read(apk.with_file_name(ROLE_FILE))) {
                    v.push(Own { path: ROLE_APK, data: data.leak(), mtime: 0 });
                }
            }
            Err(e) => eprintln!("[device] no shell: {}: {e}", apk.display()),
        }
    }
    v.extend(&theme().files);
    v.leak()
}

/// The file or folder an environment variable names (`0`: none), or else
/// the one of this name beside the running program, if there.
fn chosen(var: &str, beside: &str) -> Option<PathBuf> {
    match std::env::var_os(var) {
        Some(p) if p == "0" => None,
        Some(p) => Some(p.into()),
        None => std::env::current_exe().ok().map(|e| e.with_file_name(beside)).filter(|p| p.exists()),
    }
}

/// When a file was last changed, in seconds since 1970 (0: unknown).
fn mtime(p: &Path) -> u64 {
    let time = std::fs::metadata(p).and_then(|m| m.modified()).ok();
    time.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |t| t.as_secs())
}

/// HyperFluid's look for Android itself (`shell/build_overlays.py`): static
/// resource overlays for `/product/overlay` and the boot animation. The
/// overlay manager takes overlays on this partition as the system's own.
#[derive(Default)]
pub struct Theme {
    files: Vec<Own>,
    /// Lines for the end of the product partition's build.prop.
    props: String,
    /// Changes whenever a file does (empty: no theme).
    stamp: String,
}

/// Give our boot animation the screen's shape, with the word in the middle:
/// its sizes are written over those in the (stored) zip, which have room for
/// four digits. Any other file is left as it is.
fn fit_animation(zip: &mut [u8], width: u32, height: u32) {
    let le = |z: &[u8], at: usize, n: usize| (0..n).fold(0, |v, k| v | (z[at + k] as usize) << (8 * k));
    let mut crcs = std::collections::HashMap::<Vec<u8>, [u8; 4]>::new();
    let mut size = None;
    let mut at = 0;
    while at + 46 <= zip.len() {
        // A file (its checksum, size, and the lengths of what follows), then,
        // at the end, the list of them.
        let (listed, crc, len, name, extra, more) = match &zip[at..at + 4] {
            b"PK\x03\x04" => (false, 14, 18, 26, 28, 30),
            b"PK\x01\x02" => (true, 16, 20, 28, 30, 46),
            _ => return,
        };
        let (len, names) = (le(zip, at + len, 4), at + more..at + more + le(zip, at + name, 2));
        let data = names.end + le(zip, at + extra, 2);
        let end = if listed { data + le(zip, at + 32, 2) } else { data + len };
        if end > zip.len() {
            return;
        }
        let name = zip[names].to_vec();
        if listed {
            if let Some(c) = crcs.get(&name) {
                zip[at + crc..at + crc + 4].copy_from_slice(c);
            }
        } else if name == b"desc.txt" {
            let text = String::from_utf8_lossy(&zip[data..end]).into_owned();
            let mut n = text.split(' ').map_while(|w| (w.len() == 4).then(|| w.parse::<u32>().ok()).flatten());
            let (Some(w), Some(h)) = (n.next(), n.next()) else { return };
            // The word takes three quarters of a phone's width, less of a
            // wide screen's.
            let (mut cw, mut ch) = (w * 4 / 3, w * 4 / 3 * height / width.max(1));
            if ch < h * 4 {
                (cw, ch) = (h * 4 * width / height.max(1), h * 4);
            }
            if cw.max(ch) > 9999 || cw < w {
                return;
            }
            size = Some((w, h, cw, ch));
            zip[data..data + 9].copy_from_slice(format!("{cw:04} {ch:04}").as_bytes());
        } else if let (b"part0/trim.txt", Some((w, h, cw, ch))) = (&name[..], size) {
            let line = format!("{w:04}x{h:04}+{:04}+{:04}\n", (cw - w) / 2, (ch - h) / 2);
            zip[data..end].chunks_exact_mut(line.len()).for_each(|l| l.copy_from_slice(line.as_bytes()));
        }
        if !listed && name.ends_with(b".txt") {
            let sum = zip[data..end].iter().fold(!0u32, |c, &b| (0..8).fold(c ^ b as u32, |c, _| c >> 1 ^ 0xedb8_8320 * (c & 1)));
            zip[at + crc..at + crc + 4].copy_from_slice(&(!sum).to_le_bytes());
            crcs.insert(name, (!sum).to_le_bytes());
        }
        at = end;
    }
}

/// The theme of this run, from the folder `HF_THEME` (`0`: none) or
/// `HyperFluidTheme` beside the running program.
pub fn theme() -> &'static Theme {
    static T: OnceLock<Theme> = OnceLock::new();
    T.get_or_init(|| match chosen("HF_THEME", "HyperFluidTheme") {
        Some(dir) => Theme::load(&dir).unwrap_or_else(|e| {
            eprintln!("[device] no theme: {}: {e}", dir.display());
            Theme::default()
        }),
        None => Theme::default(),
    })
}

impl Theme {
    /// A file at `product/overlay/x.apk` in the folder is the guest's
    /// `/product/overlay/x.apk`, and so on for the read-only partitions;
    /// `product.prop` holds the properties. Anything else is ignored.
    fn load(dir: &Path) -> std::io::Result<Theme> {
        std::fs::read_dir(dir)?; // (a wrong path is an error, not an empty theme)
        let mut t = Theme::default();
        for partition in ["product", "system", "system_ext", "vendor"] {
            let top = dir.join(partition);
            if top.is_dir() {
                t.add(&top, &format!("/{partition}"))?;
            }
        }
        t.files.sort_by_key(|f| f.path);
        match std::fs::read_to_string(dir.join("product.prop")) {
            Ok(p) => t.props = p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // FNV-1a of what tells the files apart.
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        let mut mix = |b: &[u8]| b.iter().for_each(|&b| hash = (hash ^ b as u64).wrapping_mul(0x100_0000_01b3));
        for f in &t.files {
            mix(f.path.as_bytes());
            mix(&f.mtime.to_le_bytes());
            mix(&f.data.len().to_le_bytes());
        }
        mix(t.props.as_bytes());
        if !t.files.is_empty() || !t.props.is_empty() {
            t.stamp = format!("{hash:016x}");
        }
        Ok(t)
    }

    fn add(&mut self, dir: &Path, guest: &str) -> std::io::Result<()> {
        for e in std::fs::read_dir(dir)? {
            let e = e?;
            let path = format!("{guest}/{}", e.file_name().to_string_lossy());
            if e.file_type()?.is_dir() {
                self.add(&e.path(), &path)?;
            } else {
                let mut data = std::fs::read(e.path())?;
                if path == "/product/media/bootanimation.zip" {
                    let d = crate::device::current();
                    fit_animation(&mut data, d.width, d.height);
                }
                self.files.push(Own { path: path.leak(), data: data.leak(), mtime: mtime(&e.path()) });
            }
        }
        Ok(())
    }
}

/// Lines for the end of the product partition's build.prop, which init
/// loads after all others: desktop mode's and the theme's (none: `None`).
pub fn product_props(desktop: bool) -> Option<&'static str> {
    static P: OnceLock<[String; 2]> = OnceLock::new();
    let p = P.get_or_init(|| [theme().props.clone(), format!("{PRODUCT_PROPS}{}", theme().props)]);
    Some(p[desktop as usize].as_str()).filter(|p| !p.is_empty())
}
const PRODUCT_PROPS: &str = "# HyperFluid desktop mode.\nro.build.characteristics=tablet,emulator\n";

/// The mode of the last boot, and its theme's stamp if it had one, in the
/// root directory (hidden from the guest; no file: phone).
pub const MODE_FILE: &str = ".hfmode";

/// Android is about to boot from `root` in this mode, with this theme. The package manager
/// keeps parsed packages in a directory named after the build, and what it
/// parsed depends on the device's features. After a change of either, rename
/// that directory: the package manager removes caches it doesn't know
/// ("Destroying unknown cache") and parses again.
pub fn booting(root: &Path, desktop: bool, theme: &Theme) {
    let mode = if desktop { "desktop" } else { "phone" };
    let mode = format!("{mode} {}", theme.stamp);
    let mode = mode.trim_end();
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
    // The colours SystemUI made from the wallpaper without our theme are
    // overlays too, later than ours, and it leaves them be with ours on.
    if !theme.stamp.is_empty() {
        for f in std::fs::read_dir(root.join("data/resource-cache")).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if name.starts_with("com.android.systemui-") && name.ends_with(".frro") {
                if let Err(e) = std::fs::remove_file(f.path()) {
                    eprintln!("[device] can't remove {}: {e}", f.path().display());
                    return;
                }
            }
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
        let none = Theme::default();
        std::fs::create_dir_all(cache.join("abc")).unwrap();
        std::fs::write(cache.join("abc/app"), "x").unwrap();
        booting(&root, false, &none); // as before there were modes
        assert!(cache.join("abc/app").exists() && !root.join(MODE_FILE).exists());
        booting(&root, true, &none);
        assert!(!cache.join("abc").exists() && cache.join("abc.old/app").exists());
        // (Android made its cache for this mode.)
        std::fs::remove_dir_all(cache.join("abc.old")).unwrap();
        std::fs::create_dir(cache.join("abc")).unwrap();
        booting(&root, true, &none);
        assert!(cache.join("abc").exists());
        booting(&root, false, &none);
        assert!(!cache.join("abc").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_boot_animation_fits_the_screen() {
        // One file in a stored zip: its own entry, and the list's.
        let entry = |name: &str, data: &str, listed: bool| {
            let mut z = if listed { vec![0; 46] } else { vec![0; 30] };
            let (sig, len, n) = if listed { (b"PK\x01\x02", 20, 28) } else { (b"PK\x03\x04", 18, 26) };
            z[..4].copy_from_slice(sig);
            (z[len], z[n]) = (data.len() as u8, name.len() as u8);
            z.extend(name.bytes());
            if !listed {
                z.extend(data.bytes());
            }
            z
        };
        let files = [("desc.txt", "0480 0160 15\n"), ("part0/trim.txt", "0480x0160+0000+0000\n0480x0160+0000+0000\n")];
        let zip: Vec<u8> = [false, true].iter().flat_map(|&l| files.iter().flat_map(move |f| entry(f.0, f.1, l))).collect();
        let has = |z: &[u8], t: &str| z.windows(t.len()).any(|w| w == t.as_bytes());
        let mut phone = zip.clone();
        fit_animation(&mut phone, 720, 1560);
        assert!(has(&phone, "0640 1386 15\n") && has(&phone, &"0480x0160+0080+0613\n".repeat(2)));
        // The list has the new checksum too.
        let at = phone.len() - 46 - 14;
        let first = 30 + 8 + 13;
        assert_ne!(phone[first + 14..first + 18], [0; 4]);
        assert_eq!(phone[at + 16..at + 20], phone[first + 14..first + 18]);
        let mut wide = zip.clone();
        fit_animation(&mut wide, 1440, 810);
        assert!(has(&wide, "1137 0640 15\n") && has(&wide, "0480x0160+0328+0240\n"));
        let mut other = b"zip".to_vec();
        fit_animation(&mut other, 1, 1);
        assert_eq!(other, b"zip");
    }

    #[test]
    fn a_theme_is_a_folder_of_files_for_the_partitions() {
        let root = std::env::temp_dir().join(format!("hftheme-test-{}", std::process::id()));
        let dir = root.join("theme");
        assert!(Theme::load(&dir).is_err());
        std::fs::create_dir_all(dir.join("product/overlay")).unwrap();
        std::fs::create_dir_all(dir.join("product/media")).unwrap();
        std::fs::create_dir_all(dir.join("data")).unwrap();
        assert_eq!(Theme::load(&dir).unwrap().stamp, "");
        std::fs::write(dir.join("product/overlay/a.apk"), "apk").unwrap();
        std::fs::write(dir.join("product/media/bootanimation.zip"), "zip").unwrap();
        std::fs::write(dir.join("data/x"), "not a read-only partition").unwrap();
        std::fs::write(dir.join("product.prop"), "a=b\n").unwrap();
        let t = Theme::load(&dir).unwrap();
        let files: Vec<_> = t.files.iter().map(|f| (f.path, f.data)).collect();
        assert_eq!(files, [("/product/media/bootanimation.zip", &b"zip"[..]), ("/product/overlay/a.apk", b"apk")]);
        assert!(t.files.iter().all(|f| f.mtime > 0));
        assert_eq!(t.props, "a=b\n");

        // Android notices a theme, and a change of it: once each.
        let guest = root.join("root");
        let (cache, colours) = (guest.join("data/system/package_cache"), guest.join("data/resource-cache"));
        std::fs::create_dir_all(&colours).unwrap();
        let boot = |t: &Theme| {
            std::fs::create_dir_all(cache.join("abc")).unwrap();
            std::fs::write(colours.join("com.android.systemui-accent-1.frro"), "x").unwrap();
            std::fs::write(colours.join("product@overlay@a.apk@idmap"), "x").unwrap();
            booting(&guest, false, t);
            assert!(colours.join("product@overlay@a.apk@idmap").exists());
            let seen = !cache.join("abc").exists();
            (seen, !colours.join("com.android.systemui-accent-1.frro").exists())
        };
        assert_eq!(boot(&Theme::default()), (false, false));
        assert_eq!(boot(&t), (true, true));
        assert_eq!(boot(&Theme::load(&dir).unwrap()), (false, false));
        std::fs::write(dir.join("product/overlay/a.apk"), "newer").unwrap();
        assert_eq!(boot(&Theme::load(&dir).unwrap()), (true, true));
        assert_eq!(boot(&Theme::default()), (true, false));
        let _ = std::fs::remove_dir_all(&root);
    }
}
