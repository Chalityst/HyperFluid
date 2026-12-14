# HyperFluid

A high-performance Android emulator written from scratch in Rust.

> Status: **early prototype.** The AArch64 CPU core runs bare ARM64 machine
> code with a Linux syscall layer. It does not boot Android yet.

## Why from scratch

Android apps are ARM64 Linux processes. HyperFluid builds up in layers so each
one can be measured and optimized on its own:

1. **CPU core**: AArch64 decoder plus a cached-decode interpreter *(in progress: interpreter working)*
2. **Linux user mode**: run bionic/Android ELF binaries directly by emulating syscalls (like `qemu-user`)
3. **JIT**: translate hot basic blocks to host x86-64/ARM64 code
4. **Android runtime**: bionic, linker, ART, binder, GPU passthrough
5. **Google services**: run apps that depend on Google Play Services (sign-in,
   push notifications via FCM, Maps, location, in-app billing, Play Integrity).
   Google's own GMS apps can't be bundled without a license from Google, so
   HyperFluid will support two routes: [microG](https://microg.org/) (open-source
   GMS replacement, shipped by default) and user-installed Google Play packages.
6. **Full system** (optional): MMU, exception levels, GIC, timers, virtio devices, Android kernel

## Layout

```
crates/
  hf-core/   CPU, decoder, memory, Linux syscall layer, test assembler
  hf-cli/    `hf` binary: run raw binaries, benchmark
```

Key design choices in `hf-core`:

- Each instruction is decoded **once** into a compact `Op` enum and kept in a
  per-4 KiB-page cache. The hot loop never parses instruction bits again.
- Stores invalidate cached decodes for the bytes they touch, so
  self-modifying and JIT-generated guest code stays correct.
- The CPU core knows nothing about operating systems. `SVC` returns control to
  a pluggable OS layer (`linux.rs` today).

## Supported AArch64 subset

MOVZ/MOVN/MOVK, ADR/ADRP, ADD/SUB (immediate, shifted, extended, with flags),
AND/ORR/EOR/ANDS/BIC/ORN/EON (immediate and shifted), SBFM/BFM/UBFM (LSL, LSR,
ASR, SXTW, UBFX...), EXTR/ROR, B/BL/B.cond/CBZ/CBNZ/TBZ/TBNZ/BR/BLR/RET,
LDR/STR (all integer sizes, signed loads, unsigned/unscaled/pre/post/register
offset, literal), LDP/STP/LDPSW, MADD/MSUB/SMADDL/UMADDL/SMULH/UMULH,
UDIV/SDIV, LSLV/LSRV/ASRV/RORV, CSEL/CSINC/CSINV/CSNEG, CCMP/CCMN,
CLZ/RBIT/REV*, SVC/BRK/HLT, hints and barriers.

Not yet: floating point/SIMD (NEON), atomics (LDXR/STXR, LSE), MRS/MSR
(including `TPIDR_EL0`, which bionic TLS needs), system registers, MMU.

## Usage

```powershell
cargo test
cargo run --release -p hf-cli -- bench
cargo run --release -p hf-cli -- run program.bin --base 0x400000
```

`hf run` loads a raw (not ELF) little-endian AArch64 image and supports the
`write` and `exit` syscalls.

## Performance

`hf bench` runs 1 billion guest instructions in a tight ALU loop. The
first-pass interpreter does about **80 MIPS** in a release build on the
development machine. Next steps for speed:

- Basic-block decoding with direct block chaining (no per-instruction cache lookup)
- Lazy flag evaluation
- Threaded dispatch, then a baseline JIT for hot blocks
