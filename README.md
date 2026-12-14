# HyperFluid

A high-performance Android emulator written from scratch in Rust.

> Status: **early prototype.** HyperFluid runs static ARM64 Linux executables
> built by a real compiler, including floating-point and NEON (SIMD) code. It
> does not boot Android yet.

## Why from scratch

Android apps are ARM64 Linux processes. HyperFluid builds up in layers so each
one can be measured and optimized on its own:

1. **CPU core**: AArch64 decoder plus a cached-decode interpreter *(integer, floating point and NEON done; half precision and crypto to do)*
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
  hf-core/   CPU, decoder, FP/SIMD, memory, ELF loader, Linux process layer, test assembler
  hf-cli/    `hf` binary: run programs, benchmark
guest/
  common/    shared guest runtime (_start, syscalls, heap) and numeric workloads
  selftest/  integer test program (AArch64, soft-float)
  fpsimd/    floating-point/NEON test program (AArch64, hardware float, auto-vectorized)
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
- Floating point follows Arm rules where they differ from x86: the default
  NaN is positive (`0x7ff8...`, x86 gives `0xfff8...`), NaN propagation order,
  signed-zero min/max, and saturating float-to-int conversion.

## Testing against real compiler output

The guest programs in `guest/` are compiled by rustc/LLVM for AArch64 and
their ELF files are checked in as test fixtures. `guest/common/workloads.rs`
(Mandelbrot, series, conversions, integer and float vector loops, matrices,
float formatting) uses only IEEE basic operations, so its results are
bit-exact on any CPU: the host test compiles the same file natively and
requires HyperFluid's output to match **bit for bit**. Arm-specific behavior
(default NaN, fused multiply-add, rounding modes, square root) is checked
inside the guest.

## Supported AArch64 subset

MOVZ/MOVN/MOVK, ADR/ADRP, ADD/SUB (immediate, shifted, extended, with flags),
ADC/SBC, AND/ORR/EOR/ANDS/BIC/ORN/EON (immediate and shifted), SBFM/BFM/UBFM
(LSL, LSR, ASR, SXTW, UBFX...), EXTR/ROR, B/BL/B.cond/CBZ/CBNZ/TBZ/TBNZ/BR/BLR/RET,
LDR/STR (all integer sizes, signed loads, unsigned/unscaled/pre/post/register
offset, literal), LDP/STP/LDPSW, MADD/MSUB/SMADDL/UMADDL/SMULH/UMULH,
UDIV/SDIV, LSLV/LSRV/ASRV/RORV, CSEL/CSINC/CSINV/CSNEG, CCMP/CCMN,
CLZ/RBIT/REV*, SVC/BRK/HLT, hints, barriers and cache maintenance.

Atomics: LDXR/STXR/LDAXR/STLXR (and pair forms), LDAR/STLR, CAS, and LSE
LDADD/LDCLR/LDEOR/LDSET/LD{S,U}{MAX,MIN}/SWP.

System registers: TPIDR_EL0 (thread pointer for TLS), NZCV, FPCR, FPSR,
CNTVCT_EL0, CNTFRQ_EL0, CTR_EL0, DCZID_EL0, MIDR_EL1.

Floating point (single and double): loads/stores of B/H/S/D/Q registers (all
addressing modes, pairs), FMOV (register, general, immediate), FADD/FSUB/FMUL/
FDIV/FNMUL, FMAX/FMIN/FMAXNM/FMINNM, FABS/FNEG/FSQRT, FMADD/FMSUB/FNMADD/FNMSUB,
FCMP/FCMPE/FCCMP/FCSEL, FCVT (single/double), FRINT*, FCVT{N,P,M,Z,A}{S,U},
SCVTF/UCVTF (including fixed-point forms).

NEON: LD1-LD4/ST1-ST4 (multiple and single structure, LDnR), integer
three-same (ADD/SUB/MUL/MLA/MLS, saturating and halving add/sub, compares,
min/max, absolute difference, pairwise, shifts by register, logic/BSL/BIT/BIF),
two-register misc (REV, CNT, CLZ/CLS, ABS/NEG, compares with zero, XTN and
saturating narrows, ADDLP), across lanes (ADDV, ADDLV, MAXV/MINV, FMAXV...),
DUP/INS/UMOV/SMOV, MOVI/MVNI/ORR/BIC (immediate), shifts by immediate
(SHL/SHR/SRA/rounding/SLI/SRI/narrowing/SSHLL), ZIP/UZP/TRN, EXT, TBL/TBX,
widening and narrowing three-different ops (ADDL/SUBL/MULL/MLAL/ABDL/ADDHN...),
by-element MUL/MLA/FMUL/FMLA/MULL, and the floating-point vector forms of
arithmetic, compares, rounding, conversions and reciprocal estimates.

Not yet: half precision, crypto (AES/SHA), polynomial multiply-long,
saturating shifts by register; MMU and exception levels.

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
cargo run --release -p hf-cli -- run crates/hf-core/tests/fixtures/fpsimd.elf
cargo run --release -p hf-cli -- run crates/hf-core/tests/fixtures/selftest.elf --strace -- hello
```

`hf run` takes a static AArch64 ELF executable, or a raw little-endian image
with `--base ADDR`. Arguments after `--` are passed to the guest.

To rebuild the guest programs (needs
`rustup target add aarch64-unknown-none-softfloat aarch64-unknown-none`):

```sh
./guest/build.sh
```

## Performance

`hf bench` runs 1 billion guest instructions in a tight ALU loop. The
first-pass interpreter does roughly **60-95 MIPS** in a release build on the
development machine (the numbers vary with machine load). Next steps for speed:

- Basic-block decoding with direct block chaining (no per-instruction cache lookup)
- Lazy flag evaluation
- Threaded dispatch, then a baseline JIT for hot blocks
