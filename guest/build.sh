#!/bin/sh
# Rebuild the guest test fixtures. Needs:
#   rustup target add aarch64-unknown-none-softfloat aarch64-unknown-none
set -e
here="$(cd "$(dirname "$0")" && pwd)"
fixtures="$here/../crates/hf-core/tests/fixtures"
(cd "$here/selftest" && cargo build --release)
cp "$here/selftest/target/aarch64-unknown-none-softfloat/release/selftest" "$fixtures/selftest.elf"
(cd "$here/fpsimd" && cargo build --release)
cp "$here/fpsimd/target/aarch64-unknown-none/release/fpsimd" "$fixtures/fpsimd.elf"
(cd "$here/posix" && cargo build --release)
cp "$here/posix/target/aarch64-unknown-none/release/posix" "$fixtures/posix.elf"
echo "updated fixtures: selftest.elf fpsimd.elf posix.elf"
