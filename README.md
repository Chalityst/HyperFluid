# HyperFluid

A high-performance Android emulator written from scratch in Rust.

> Status: **early prototype.** HyperFluid runs static ARM64 Linux executables
> built by a real compiler (integer code only, no floating point yet). It does
> not boot Android yet.

## Why from scratch

Android apps are ARM64 Linux processes. HyperFluid builds up in layers so each
one can be measured and optimized on its own:

1. **CPU core**: AArch64 decoder plus a cached-decode interpreter *(integer instructions done; floating point/SIMD next)*
2. **Linux user mode**: run bionic/Android ELF binaries directly by emulating syscalls (like `qemu-user`)
   *(in progress: static ELF loading, process stack, memory and basic syscalls work; files, threads, signals and dynamic linking to do)*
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
  hf-core/   CPU, decoder, memory, ELF loader, Linux process layer, test assembler
  hf-cli/    `hf` binary: run programs, benchmark
guest/
  selftest/  freestanding Rust program compiled for AArch64; its ELF is a test fixture
```

Key design choices in `hf-core`:

- Each instruction is decoded **once** into a compact `Op` enum and kept in a
  per-4 KiB-page cache. The hot loop never parses instruction bits again.
- Stores invalidate cached decodes for the bytes they touch, so
  self-modifying and JIT-generated guest code stays correct.
- The CPU core knows nothing about operating systems. `SVC` returns control to
  a pluggable OS layer (`linux.rs` today).
- Guest runs are deterministic: the random seed and the virtual counter
  (`CNTVCT_EL0`, which counts retired instructions) don't depend on the host.

## Supported AArch64 subset

MOVZ/MOVN/MOVK, ADR/ADRP, ADD/SUB (immediate, shifted, extended, with flags),
AND/ORR/EOR/ANDS/BIC/ORN/EON (immediate and shifted), SBFM/BFM/UBFM (LSL, LSR,
ASR, SXTW, UBFX...), EXTR/ROR, B/BL/B.cond/CBZ/CBNZ/TBZ/TBNZ/BR/BLR/RET,
LDR/STR (all integer sizes, signed loads, unsigned/unscaled/pre/post/register
offset, literal), LDP/STP/LDPSW, MADD/MSUB/SMADDL/UMADDL/SMULH/UMULH,
UDIV/SDIV, LSLV/LSRV/ASRV/RORV, CSEL/CSINC/CSINV/CSNEG, CCMP/CCMN,
CLZ/RBIT/REV*, SVC/BRK/HLT, hints, barriers and cache maintenance.

Atomics: LDXR/STXR/LDAXR/STLXR (and pair forms), LDAR/STLR, CAS, and LSE
LDADD/LDCLR/LDEOR/LDSET/LD{S,U}{MAX,MIN}/SWP.

System registers: TPIDR_EL0 (thread pointer for TLS), NZCV, FPCR, FPSR,
CNTVCT_EL0, CNTFRQ_EL0, CTR_EL0, DCZID_EL0, MIDR_EL1.

Not yet: floating point and SIMD (NEON), which most real Android libraries
use; MMU and exception levels.

## Linux syscalls

`read` (stdin at EOF), `write`, `writev`, `exit`, `exit_group`, `brk`,
anonymous `mmap`, `munmap`, `mprotect`, `madvise`, `clock_gettime`, `uname`,
`getrandom`, `getpid`/`gettid`/`getuid` and friends, `set_tid_address`,
`set_robust_list`, `futex`, signal setup (accepted, no delivery yet).
File access returns `ENOENT` until the filesystem layer exists. Unknown
syscalls return `ENOSYS`; run with `--strace` to see them.

## Usage

```powershell
cargo test
cargo run --release -p hf-cli -- bench
cargo run --release -p hf-cli -- run crates/hf-core/tests/fixtures/selftest.elf --strace -- hello
```

`hf run` takes a static AArch64 ELF executable, or a raw little-endian image
with `--base ADDR`. Arguments after `--` are passed to the guest.

To rebuild the guest self-test (needs `rustup target add aarch64-unknown-none-softfloat`):

```sh
./guest/build.sh
```

## Performance

`hf bench` runs 1 billion guest instructions in a tight ALU loop. The
first-pass interpreter does about **80-95 MIPS** in a release build on the
development machine. Next steps for speed:

- Basic-block decoding with direct block chaining (no per-instruction cache lookup)
- Lazy flag evaluation
- Threaded dispatch, then a baseline JIT for hot blocks
