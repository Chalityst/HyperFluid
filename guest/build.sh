#!/bin/sh
# Rebuild the guest test fixtures. Needs: rustup target add aarch64-unknown-none-softfloat
set -e
cd "$(dirname "$0")/selftest"
cargo build --release
cp target/aarch64-unknown-none-softfloat/release/selftest ../../crates/hf-core/tests/fixtures/selftest.elf
echo "updated crates/hf-core/tests/fixtures/selftest.elf"
