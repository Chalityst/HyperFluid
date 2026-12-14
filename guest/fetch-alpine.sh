#!/bin/sh
# Download Alpine Linux's AArch64 minirootfs (about 4 MB) from the official
# mirror, verify its SHA-256 against Alpine's release index, and extract it.
# Used by the opt-in dynamic-linking test (crates/hf-core/tests/alpine.rs):
#
#   ./guest/fetch-alpine.sh /path/to/alpine-root
#   HF_ALPINE_ROOT=/path/to/alpine-root cargo test --test alpine
#
# Symlinks (e.g. /bin/sh -> busybox) may fail to extract on Windows; the test
# only needs /bin/busybox and /lib/ld-musl-aarch64.so.1.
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
tar -xzf "$file" || echo "(some symlinks could not be created; that is fine)"
rm -f "$file" latest-releases.yaml
echo "Alpine root ready in $dest"
