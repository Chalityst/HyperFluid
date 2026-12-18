#!/bin/sh
# Download Google's Android 14 ARM64 emulator system image (AOSP, no Google
# apps; about 672 MiB) from the Android SDK repository, verify its SHA-1
# against Google's catalog, and extract a guest root with `hf image`:
# the system, system_ext, product and vendor partitions, plus every APEX
# package (compressed .capex ones decompressed first) mounted under /apex
# as apexd would.
#
# The image is distributed under the Android Software Development Kit
# License Agreement; downloading it means accepting that license.
#
# Used by the opt-in Android test (crates/hf-core/tests/android.rs):
#
#   cargo build --release
#   ./guest/fetch-android.sh /path/to/android-root
#   HF_ANDROID_ROOT=/path/to/android-root cargo test --release --test android
#
# Symlinks that the host can't create (Windows without Developer Mode) are
# kept in `.symlinks` tables, which HyperFluid's file system reads.
set -eu
dest="${1:?usage: fetch-android.sh DEST_DIR}"
here="$(cd "$(dirname "$0")" && pwd)"
hf="$here/../target/release/hf"
[ -x "$hf" ] || hf="$hf.exe"
[ -x "$hf" ] || { echo "build hf first: cargo build --release" >&2; exit 1; }
repo="https://dl.google.com/android/repository/sys-img/android"
zip="arm64-v8a-34_r04.zip"
work="$dest.download"
mkdir -p "$work" "$dest"
cd "$work"
curl -fsSL -o catalog.xml "$repo/sys-img2-3.xml"
sum=$(grep -B3 "<url>$zip</url>" catalog.xml | sed -n 's/.*<checksum type="sha1">\([0-9a-f]*\)<.*/\1/p' | head -1)
[ -n "$sum" ] || { echo "no checksum for $zip in the catalog" >&2; exit 1; }
[ -f "$zip" ] || { echo "downloading $zip"; curl -fSL -o "$zip" "$repo/$zip"; }
echo "$sum  $zip" | sha1sum -c -
if command -v unzip >/dev/null; then
  unzip -oq "$zip" -d unpacked
else
  powershell -NoProfile -Command "Expand-Archive -Force -Path '$zip' -DestinationPath unpacked"
fi
img="$(cd unpacked/arm64-v8a && pwd)/system.img"
export MSYS_NO_PATHCONV=1
"$hf" image "$img" --part system extract / "$dest"
for p in system_ext product vendor; do
  "$hf" image "$img" --part "$p" extract / "$dest/$p"
done
for a in "$dest"/system/apex/*.apex "$dest"/system/apex/*.capex; do
  b=$(basename "$a"); b="${b%.*}"
  if [ "${a%.capex}" != "$a" ]; then
    # A compressed APEX: its .apex is inside, deflated.
    "$hf" image "$a" decompress "$work/$b.apex" >/dev/null
    a="$work/$b.apex"
  fi
  "$hf" image "$a" extract / "$dest/apex/$b" >/dev/null
  # The mount point is the module name from apex_manifest.pb (field 1).
  m="$dest/apex/$b/apex_manifest.pb"
  len=$(od -An -tu1 -j1 -N1 "$m" | tr -d ' ')
  name=$(tail -c +3 "$m" | head -c "$len")
  if [ -n "$name" ] && [ "$name" != "$b" ]; then
    rm -rf "${dest:?}/apex/$name"
    mv "$dest/apex/$b" "$dest/apex/$name"
  fi
done
# What init does at boot: generate the dynamic linker's configuration.
"$hf" run --root "$dest" /apex/com.android.runtime/bin/linkerconfig -- --target /linkerconfig
echo "Android root ready in $dest"
