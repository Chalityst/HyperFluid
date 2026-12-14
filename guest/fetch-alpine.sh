#!/bin/sh
# Download Alpine Linux's AArch64 minirootfs (about 4 MB) from the official
# mirror, verify its SHA-256 against Alpine's release index, and extract it.
# Used by the opt-in dynamic-linking test (crates/hf-core/tests/alpine.rs):
#
#   ./guest/fetch-alpine.sh /path/to/alpine-root
#   HF_ALPINE_ROOT=/path/to/alpine-root cargo test --test alpine
#
# Symlinks to files (e.g. /bin/sh -> /bin/busybox) are replaced by hard links
# inside the root: Windows often cannot create symlinks, and on Linux an
# absolute symlink would point at the host's own /bin/busybox.
set -eu
dest="${1:?usage: fetch-alpine.sh DEST_DIR}"
base="https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/aarch64"
mkdir -p "$dest"
cd "$dest"
curl -fsSL -o latest-releases.yaml "$base/latest-releases.yaml"
file=$(grep -A12 'flavor: alpine-minirootfs' latest-releases.yaml | sed -n 's/^ *file: //p' | head -1)
sum=$(grep -A12 'flavor: alpine-minirootfs' latest-releases.yaml | sed -n 's/^ *sha256: //p' | head -1)
echo "downloading $file"
curl -fsSL -o "$file" "$base/$file"
echo "$sum  $file" | sha256sum -c -
tar -xzf "$file" 2>/dev/null || true
# Recreate symlinks to files as hard links within the root.
tar -tvzf "$file" | awk '$1 ~ /^l/ { print $6, $8 }' | while read -r link target; do
  link=${link#./}
  case "$target" in
    /*) src="${target#/}" ;;
    *) src="$(dirname "$link")/$target" ;;
  esac
  if [ -f "$src" ] && [ ! -d "$src" ]; then
    rm -f "$link"
    ln "$src" "$link"
  fi
done
rm -f "$file" latest-releases.yaml
echo "Alpine root ready in $dest"
