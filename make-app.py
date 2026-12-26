"""Put HyperFluid together as an app: one folder that needs nothing else.

    python make-app.py <to> --built <folder> --image <folder> --angle <folder>

built: has hf.exe, hf-manager.exe, HyperFluidShell.apk, HyperFluidDesktop.apk
       and HyperFluidTheme
image: Google's Android image (system.img, kernel-ranchu, ...)
angle: has libEGL.dll and libGLESv2.dll

Run it again to update the app; its phones (the folder `home`) are kept.
Google's image may not be passed on to others, so neither may the folder made.
"""
import argparse, os, shutil
from pathlib import Path

ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
ap.add_argument("to", type=Path)
for name in ("built", "image", "angle"):
    ap.add_argument("--" + name, type=Path, required=True)
a = ap.parse_args()


def place(src, dst):
    """A big file that never changes: a second name for it if it can be, or a copy."""
    if dst.exists() and (dst.stat().st_size, int(dst.stat().st_mtime)) == (src.stat().st_size, int(src.stat().st_mtime)):
        return
    dst.unlink(missing_ok=True)
    try:
        os.link(src, dst)
    except OSError:
        shutil.copy2(src, dst)


for d in ("home", "image", "angle"):
    (a.to / d).mkdir(parents=True, exist_ok=True)
for f in a.image.iterdir():
    if f.is_file():
        place(f, a.to / "image" / f.name)
for f in ("libEGL.dll", "libGLESv2.dll", "d3dcompiler_47.dll"):
    if f != "d3dcompiler_47.dll" or (a.angle / f).exists():
        shutil.copy2(a.angle / f, a.to / "angle" / f)
shutil.copy2(a.built / "hf-manager.exe", a.to / "HyperFluid.exe")
for f in ("hf.exe", "HyperFluidShell.apk", "HyperFluidDesktop.apk"):
    shutil.copy2(a.built / f, a.to / f)
shutil.copytree(a.built / "HyperFluidTheme", a.to / "HyperFluidTheme", dirs_exist_ok=True)
print("Ready:", a.to / "HyperFluid.exe")
