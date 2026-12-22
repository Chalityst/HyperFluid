"""Build HyperFluid's Android theme: python shell/build_overlays.py [out folder]

Makes the folder HyperFluidTheme (by default in shell/build/), which hf.exe
shows to Android's read-only partitions (HF_THEME, see desktop.rs): a file
at product/overlay/x.apk there is /product/overlay/x.apk in Android.

- product/overlay/HyperFluid-*.apk: one static runtime resource overlay per
  folder in shell/overlays/. The palette below is written into the ones for
  Android itself and Settings.
- product/media/bootanimation.zip (see bootanimation.py).
- product.prop: lines for the end of the product partition's build.prop.

Needs what build.py needs; of several platforms in HF_ANDROID_SDK it uses
the last by path. The names replaced are Android 17's; a name another version
doesn't have is skipped there. The overlays have no code and, being
preinstalled, need no platform key.
"""
import os, pathlib, shutil, subprocess, sys
import bootanimation

here = pathlib.Path(__file__).resolve().parent
sdk = pathlib.Path(os.environ.get("HF_ANDROID_SDK") or sys.exit("set HF_ANDROID_SDK (see the top of build.py)"))
work = here / "build" / "overlays"
theme = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else here / "build" / "HyperFluidTheme"
exe = ".exe" if os.name == "nt" else ""

TARGETS = {
    "android": "android",
    "systemui": "com.android.systemui",
    "settings": "com.android.settings",
    "documentsui": "com.android.documentsui",
    "dialer": "com.android.dialer",
    "contacts": "com.android.contacts",
    "messaging": "com.android.messaging",
    "deskclock": "com.android.deskclock",
    "calendar": "com.android.calendar",
}

MANIFEST = """<manifest xmlns:android="http://schemas.android.com/apk/res/android" package="com.hyperfluid.theme.{name}" android:versionCode="{version}" android:versionName="1">
    <uses-sdk android:minSdkVersion="34" android:targetSdkVersion="34" />
    <application android:hasCode="false" android:label="HyperFluid theme" />
    <overlay android:targetPackage="{target}"{names} android:isStatic="true" android:priority="50" />
</manifest>
"""

# An app that lists what overlays may change wants the list's name.
LISTS = {"documentsui": "DocumentsUICustomization"}

# Settings' grouped cards and coloured icons: a design it has built in, behind
# this property.
PROPS = "is_expressive_design_enabled=true\n"

# ---- The palette ----

TONES = (0, 10, 50, 100, 200, 300, 400, 500, 600, 700, 800, 900, 1000)
GREYS = "FFFFFF FAFAFC F4F4F7 ECECF0 DCDCE2 C2C2CA A0A0A9 80808A 6A6A72 4A4A51 2C2C31 101012 000000"
SCALES = {
    "neutral1": GREYS,
    "neutral2": GREYS,
    "accent1": "FFFFFF F7F9FF EAF0FF D8E4FF B3CAFF 8FB1FF 6F9BFF 4A81FF 2F6BFF 1F52D1 153B9A 0B2360 000000",
    "accent2": "FFFFFF F8F9FC EFF1F6 E1E5EE C8CEDC ABB3C6 8C95AB 717A91 5A6379 454D60 2F3545 1A1F2B 000000",
    "accent3": "FFFFFF F3FCFA DEF7F2 BDEEE5 8FDFD2 5DCBBB 36B3A2 1F9A8A 137D70 0D6157 08463F 042C28 000000",
    "error": "FFFFFF FFF8F7 FFEDEB FFDAD7 FFB4AE FF8A82 FA5F56 E8453C D0342C A8251F 7F1914 520D0A 000000",
}
# Android draws dark mode's grounds and cards with the darkest tones: true
# black and #17171A there; and its accents with the lightest ones.
NIGHT = {"neutral1": {900: "000000", 800: "17171A", 700: "26262B"}, "neutral2": {900: "000000", 800: "17171A", 700: "26262B"},
         "accent1": {100: "6F9BFF", 200: "6F9BFF"}}

# Roles: light, dark.
ROLES = {
    "primary": ("2F6BFF", "6F9BFF"), "on_primary": ("FFFFFF", "00112E"),
    "primary_container": ("D8E4FF", "1B3A86"), "on_primary_container": ("0B2360", "D8E4FF"),
    "primary_dim": ("1F52D1", "4A81FF"), "inverse_primary": ("6F9BFF", "2F6BFF"), "surface_tint": ("2F6BFF", "6F9BFF"),
    "secondary": ("5A6379", "ABB3C6"), "on_secondary": ("FFFFFF", "1A1F2B"),
    "secondary_container": ("E1E5EE", "2A2E39"), "on_secondary_container": ("1A1F2B", "E1E5EE"), "secondary_dim": ("454D60", "8C95AB"),
    "tertiary": ("137D70", "5DCBBB"), "on_tertiary": ("FFFFFF", "042C28"),
    "tertiary_container": ("BDEEE5", "0D6157"), "on_tertiary_container": ("042C28", "BDEEE5"), "tertiary_dim": ("0D6157", "36B3A2"),
    "error": ("D0342C", "FF8A82"), "on_error": ("FFFFFF", "520D0A"),
    "error_container": ("FFDAD7", "7F1914"), "on_error_container": ("520D0A", "FFDAD7"), "error_dim": ("A8251F", "FA5F56"),
    "background": ("F4F4F7", "000000"), "on_background": ("101012", "F4F4F7"),
    "surface": ("F4F4F7", "000000"), "on_surface": ("101012", "F4F4F7"),
    "surface_variant": ("E6E6EB", "26262B"), "on_surface_variant": ("6A6A72", "A0A0A9"),
    "surface_dim": ("E4E4E9", "000000"), "surface_bright": ("FFFFFF", "17171A"),
    "surface_container_lowest": ("FFFFFF", "000000"), "surface_container_low": ("FAFAFC", "0C0C0E"),
    "surface_container": ("F4F4F7", "000000"), "surface_container_high": ("ECECF0", "1F1F23"),
    "surface_container_highest": ("E4E4E9", "2A2A2F"), "under_surface": ("F4F4F7", "000000"),
    "inverse_surface": ("2C2C31", "ECECF0"), "inverse_on_surface": ("F4F4F7", "101012"),
    "outline": ("A0A0A9", "6A6A72"), "outline_variant": ("DCDCE2", "2C2C31"),
    "control_activated": ("2F6BFF", "6F9BFF"), "control_normal": ("6A6A72", "A0A0A9"),
    # The shade: its round tiles, and its panels where the GPU blurs what is
    # behind (else shade_panel_fallback).
    "shade_active": ("2F6BFF", "6F9BFF"), "on_shade_active": ("FFFFFF", "00112E"), "on_shade_active_variant": ("D8E4FF", "0B2360"),
    "shade_inactive": ("FFFFFF", "26262B"), "on_shade_inactive": ("101012", "F4F4F7"), "on_shade_inactive_variant": ("6A6A72", "A0A0A9"),
    "shade_disabled": ("E8E8ED", "121214"),
    "surface_effect_0": ("CCF4F4F7", "B3000000"), "surface_effect_0_fallback": ("F4F4F7", "000000"),
    "surface_effect_1": ("E6FFFFFF", "D917171A"), "surface_effect_2": ("FFFFFF", "26262B"),
    "surface_effect_3": ("1A2F6BFF", "266F9BFF"), "surface_effect_4": ("D92F6BFF", "D96F9BFF"),
    "theme_app": ("D8E4FF", "26262B"), "on_theme_app": ("1F52D1", "D8E4FF"), "theme_app_ring": ("2F6BFF", "6F9BFF"),
    "theme_notif": ("BDEEE5", "0D6157"), "brand_a": ("2F6BFF", "6F9BFF"),
    "clock_hour": ("101012", "F4F4F7"), "clock_minute": ("2F6BFF", "6F9BFF"), "clock_second": ("6A6A72", "A0A0A9"), "weather_temp": ("101012", "F4F4F7"),
    "widget_background": ("FFFFFF", "17171A"), "overview_background": ("E4E4E9", "17171A"),
    "palette_key_color_primary": ("2F6BFF", "2F6BFF"), "palette_key_color_secondary": ("717A91", "717A91"),
    "palette_key_color_tertiary": ("1F9A8A", "1F9A8A"), "palette_key_color_neutral": ("80808A", "80808A"), "palette_key_color_neutral_variant": ("80808A", "80808A"),
}
# The same in light and dark.
FIXED = {
    "primary_fixed": "D8E4FF", "primary_fixed_dim": "B3CAFF", "on_primary_fixed": "0B2360", "on_primary_fixed_variant": "1F52D1",
    "secondary_fixed": "E1E5EE", "secondary_fixed_dim": "C8CEDC", "on_secondary_fixed": "1A1F2B", "on_secondary_fixed_variant": "454D60",
    "tertiary_fixed": "BDEEE5", "tertiary_fixed_dim": "8FDFD2", "on_tertiary_fixed": "042C28", "on_tertiary_fixed_variant": "0D6157",
}

# Settings' first page: white pictures on these.
HOMEPAGE = {"blue": "2F6BFF", "blue_variant": "3D8BFF", "cyan": "12A5C4", "green": "22B07D", "grey": "7A7F8C", "orange": "FF8A34",
            "pink": "F2568C", "purple": "8A63F5", "red": "F0524A", "yellow": "F2B01E"}


def palette():
    """color name: (light, dark) of Android's own palette. Android 17 has a
    _light and a _dark color for each tone; Android 14 only the tone."""
    c = {}
    for scale, colors in SCALES.items():
        for tone, light in zip(TONES, colors.split()):
            pair = light, NIGHT.get(scale, {}).get(tone, light)
            c[f"system_{scale}_{tone}"] = pair
            c[f"system_{scale}_{tone}_light"], c[f"system_{scale}_{tone}_dark"] = (pair[0],) * 2, (pair[1],) * 2
    for role, (light, dark) in ROLES.items():
        c[f"system_{role}_light"], c[f"system_{role}_dark"] = (light,) * 2, (dark,) * 2
    for role, color in FIXED.items():
        for suffix in ("", "_light", "_dark"):
            c[f"system_{role}{suffix}"] = color, color
    return c


def write_colors(res, colors):
    """Both variants of each: an overlay's value counts only where it fits
    the configuration as well as the value it replaces."""
    for folder, i in (("values", 0), ("values-night", 1)):
        lines = "".join(f'    <color name="{n}">#{pair[i]}</color>\n' for n, pair in colors.items())
        (res / folder).mkdir(parents=True, exist_ok=True)
        (res / folder / "generated_colors.xml").write_text(f"<resources>\n{lines}</resources>\n", encoding="utf-8")


# ---- Building ----


def find(name):
    # (The last by path: the newest of several platforms.)
    return str(max(sdk.rglob(name), default=None) or sys.exit(f"no {name} in {sdk}"))


def run(*cmd):
    r = subprocess.run([str(c) for c in cmd], capture_output=True, text=True)
    text = "\n".join(l for l in (r.stdout + r.stderr).splitlines() if not l.startswith("WARNING:") and l.strip())
    if r.returncode:
        sys.exit(f"{pathlib.Path(str(cmd[0])).name} failed:\n{text}")
    if text:
        print(text)


def signing_key():
    """The key build.py signs the shell with, made on first use."""
    key = here / "build" / "key.jks"
    if not key.exists():
        home = subprocess.run(["java", "-XshowSettings:properties", "-version"], capture_output=True, text=True).stderr
        home = next(l.split("=", 1)[1].strip() for l in home.splitlines() if "java.home" in l)
        run(pathlib.Path(home) / "bin" / "keytool", "-genkeypair", "-keystore", key, "-storepass", "hyperfluid", "-alias", "shell", "-keyalg", "RSA", "-keysize", "2048", "-validity", "10000", "-dname", "CN=HyperFluid Shell")
    return key


def build(name, target, out):
    dir = work / name
    shutil.rmtree(dir, ignore_errors=True)
    shutil.copytree(here / "overlays" / name / "res", dir / "res")
    if name == "android":
        write_colors(dir / "res", palette())
    if name == "settings":
        write_colors(dir / "res", {f"homepage_{n}_{part}": (c, c) for n, bg in HOMEPAGE.items() for part, c in (("bg", bg), ("fg", "FFFFFF"))})
    names = f' android:targetName="{LISTS[name]}"' if name in LISTS else ""
    (dir / "AndroidManifest.xml").write_text(MANIFEST.format(name=name, target=target, names=names, version=1), encoding="utf-8")
    aapt2 = find("aapt2" + exe)
    run(aapt2, "compile", "--dir", dir / "res", "-o", dir / "res.zip")
    # (Without sharing equal entries: overlaid ones are looked up one by one.)
    run(aapt2, "link", "-I", find("android.jar"), "--manifest", dir / "AndroidManifest.xml", "--no-resource-deduping", "--no-resource-removal", "--auto-add-overlay", "-o", dir / "base.apk", dir / "res.zip")
    run(find("zipalign" + exe), "-f", "4", dir / "base.apk", dir / "aligned.apk")
    apk = out / f"HyperFluid-{name}.apk"
    run("java", "-jar", find("apksigner.jar"), "sign", "--ks", signing_key(), "--ks-pass", "pass:hyperfluid", "--v1-signing-enabled", "false", "--v4-signing-enabled", "false", "--out", apk, dir / "aligned.apk")
    print(f"{apk} ({apk.stat().st_size // 1024} KB)")


if __name__ == "__main__":
    shutil.rmtree(theme / "product", ignore_errors=True)
    overlays = theme / "product" / "overlay"
    overlays.mkdir(parents=True)
    for name, target in TARGETS.items():
        build(name, target, overlays)
    media = theme / "product" / "media"
    media.mkdir()
    bootanimation.write(media / "bootanimation.zip")
    print(media / "bootanimation.zip", f"({(media / 'bootanimation.zip').stat().st_size // 1024} KB)")
    (theme / "product.prop").write_text(PROPS, encoding="utf-8", newline="\n")
