# HyperFluid

A high-performance Android emulator written from scratch in Rust.

> Status: **early prototype.** HyperFluid runs ARM64 Linux executables built
> by a real compiler, including floating-point/NEON code, files, threads and
> processes. Real dynamically linked programs work too: Alpine Linux's
> BusyBox shell runs pipelines like `seq 1 2000 | sort -rn | head -1` through
> musl's own dynamic linker. **Real Android 14 binaries run**: `toybox` and
> the `mksh` shell from Google's AOSP ARM64 image, through Android's own
> dynamic linker (`linker64`), bionic and the Scudo allocator, including
> shell pipelines such as `seq 1 2000 | sort -rn | head -1`. **Android's own
> `init` boots**: it loads the properties, parses every `.rc` file, runs the
> boot stages through `boot` and starts some 60 of Android's services itself
> (`logd`, `servicemanager`, `vold`, `keystore2`, `bpfloader`, `statsd`,
> `audioserver`, `surfaceflinger`, `adbd`, the hardware services) and
> `zygote`; `netd` builds its firewall with Android's own `iptables`.
> **The host renderer has begun**: the image's own emulator GL driver
> reaches HyperFluid through the goldfish pipe, and HyperFluid's
> renderControl decoder answers it (EGL configs, contexts, surfaces, color
> buffers with their pixels, syncs, posted frames). `surfaceflinger` sets
> up EGL and an OpenGL ES 3 context on it and issues its first GL commands;
> decoding and running OpenGL ES on the host GPU is next, so Android's UI
> does not draw yet. **Java runs**: Android's runtime (ART) starts through
> `app_process` with its precompiled boot image, and Android's own Java
> tools (`xml2abx`, `abx2xml`) run on it.

## Why from scratch

Android apps are ARM64 Linux processes. HyperFluid builds up in layers so each
one can be measured and optimized on its own:

1. **CPU core**: AArch64 decoder plus a cached-decode interpreter *(integer, floating point and NEON done, incl. CRC32 and PMULL; half precision and the AES/SHA crypto instructions to do)*
2. **Linux user mode**: run bionic/Android ELF binaries directly by emulating syscalls (like `qemu-user`)
   *(in progress: ELF loading incl. dynamic linker, files, symlinks, pipes, poll, threads, futexes, fork/exec/wait, signal handlers, virtual time, eventfd/timerfd/epoll and Unix sockets with descriptor passing, shared memory (memfd, ashmem, MAP_SHARED), paged memory with copy-on-write fork and enforced mprotect, and the Binder driver work; internet sockets to do)*
3. **JIT**: translate hot basic blocks to host x86-64/ARM64 code
4. **Android runtime**: bionic, linker, ART, GPU passthrough *(the Binder driver, system properties, eBPF maps, cgroups and netfilter tables work; Android's `init` boots through `boot` and starts `zygote` and `netd`; ART runs Java; the host renderer's pipe and renderControl work; OpenGL ES on the host GPU, then `system_server`, next)*
5. **Google services**: run apps that depend on Google Play Services (sign-in,
   push notifications via FCM, Maps, location, in-app billing, Play Integrity).
   Google's own GMS apps can't be bundled without a license from Google, so
   HyperFluid will support two routes: [microG](https://microg.org/) (open-source
   GMS replacement, shipped by default) and user-installed Google Play packages.
6. **Full system** (optional): MMU, exception levels, GIC, timers, virtio devices, Android kernel

## Layout

```
crates/
  hf-core/   CPU, decoder, FP/SIMD, memory, ELF loader, Linux process layer, filesystem, Binder,
             Android image reader (GPT, dynamic partitions, sparse, ext4, APEX), test assembler
  hf-cli/    `hf` binary: run programs, look inside Android images, benchmark
guest/
  common/    shared guest runtime (_start, syscalls, heap) and numeric workloads
  selftest/  integer test program (AArch64, soft-float)
  fpsimd/    floating-point/NEON test program (AArch64, hardware float, auto-vectorized)
  posix/     files, threads, processes, signals, time, epoll, sockets, shared memory and Binder test program (raw syscalls)
  fetch-alpine.sh, fetch-android.sh   set up the opt-in real-distribution tests
```

Key design choices in `hf-core`:

- Each instruction is decoded **once** into a compact `Op` enum, cached in
  the guest page it came from. The hot loop never parses instruction bits
  again.
- Guest memory is **paged**, like a kernel's: a sparse 48-bit address space
  of mappings with permissions, pages allocated on first write, a software
  TLB in front, copy-on-write `fork`, and `MAP_SHARED` pages that are the very
  same pages in every process.
- Stores that reach a page holding decoded instructions invalidate the bytes
  they touch, so self-modifying and JIT-generated guest code stays correct.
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

### Real-world check: Alpine Linux

`crates/hf-core/tests/alpine.rs` runs Alpine's BusyBox (a dynamically linked
musl program) through musl's real dynamic linker: `echo`, `uname`, shell
loops, `awk` with floating point, `expr`, `cat`, `ls`, `sha256sum`, and shell
pipelines, command substitution, `xargs`, `trap`, `kill` and background jobs
(fork, exec, pipes, signals). The Alpine files are not checked in (BusyBox
is GPL), so the test is opt-in:

```sh
./guest/fetch-alpine.sh /path/to/alpine-root     # ~4 MB, SHA-256 verified
HF_ALPINE_ROOT=/path/to/alpine-root cargo test --test alpine
```

The script turns the tarball's symlinks (`/bin/sh` -> `/bin/busybox`, ...) into
hard links inside the root, so the root also works on Windows, where creating
symlinks needs Developer Mode.

### Android

A second opt-in test runs real Android 14 programs: `toybox` (`echo`, `uname`,
`ls`, `cat`, `sha256sum`) and Android's shell, through Android's dynamic linker
and bionic. `guest/fetch-android.sh` downloads Google's AOSP ARM64 emulator
image (about 672 MiB, SHA-1 checked against Google's catalog; the image is
under the Android SDK License Agreement), extracts the `system`, `system_ext`,
`product` and `vendor` partitions and every APEX into `/apex` with `hf image`
(compressed `.capex` packages are decompressed first), then runs
`linkerconfig` as `init` would:

```sh
cargo build --release
./guest/fetch-android.sh /path/to/android-root
HF_ANDROID_ROOT=/path/to/android-root cargo test --release --test android
```

The test also runs shell scripts with pipelines and command substitution,
reads and sets system properties, and starts `servicemanager`, then asks it
for its services with Android's `service` tool:

```sh
hf run --root /path/to/android-root /system/bin/sh -- -c 'servicemanager & sleep 1; service list'
```

Another runs Java: `app_process` starts ART with the boot image (its
precompiled ARM64 code runs on HyperFluid's CPU core) and Android's JNI
natives, and Android's `xml2abx`/`abx2xml` tools convert XML to Android
Binary XML and back. It uses the boot class path the boot test's run of
`init` generates. What ART needed: `mmap` address hints honored for free
ranges (ART maps its boot image at the address it was compiled for),
`membarrier`, `rt_sigtimedwait` (its signal catcher thread),
`/proc/self/stat`, the `SADALP`/`UADALP` instructions, and CRC32/PMULL
advertised in `AT_HWCAP`.

A third boots Android's own `init` (second stage) and checks that the
services it starts are running, `zygote` among them:

```sh
hf run --ps --limit 2500000000 --root /path/to/android-root /system/bin/init -- second_stage
```

`init` runs as pid 1 and does everything itself: it creates
`/dev/__properties__` and serves `property_service`, starts `ueventd`,
`apexd`, `logd`, the service managers, `vold` and the HALs, and waits for
each one-shot service. `--ps` lists the processes still running when the run
stops, with how many instructions each ran and where it is (`library+offset`).
What HyperFluid adds for it:

- **A per-run `/dev`, `/proc/sys`, `/sys/fs/bpf` and `/sys/fs/cgroup`**
  (fresh temporary directories, like the tmpfs mounts of a real boot), with
  sysctl defaults.
- **eBPF**: `bpf()` creates maps with the kernel's semantics (hash, array,
  LRU, per-CPU with one CPU, ring buffers that can be mapped), loads
  programs (kept, never run: there is no packet path yet), and pins,
  renames and opens them in `/sys/fs/bpf`, so `bpfloader` loads Android's
  BPF objects and `netd` and others find the maps.
- **cgroups**: `/proc/cgroups`, and the hierarchies of `cgroups.json`
  (`/dev/cpuctl`, `/dev/cpuset`, `/dev/blkio`, `/dev/memcg`, the v2 tree at
  `/sys/fs/cgroup`). A new cgroup directory gets its control files, and
  membership is real: a pid written to `cgroup.procs` moves the process,
  children inherit their parent's groups, and reading `cgroup.procs` lists
  the live members, which is how `libprocessgroup` stops a service.
- **Netfilter tables**: Android's `iptables` and `ip6tables` (legacy) read
  and replace whole tables through socket options on a raw socket
  (`IPT_SO_GET_INFO`, `IPT_SO_GET_ENTRIES`, `IPT_SO_SET_REPLACE`). Each
  table starts as the kernel's built-in chains with an ACCEPT policy and is
  kept as userspace last wrote it; rules are stored, not applied.
- **Internet sockets without a network**: `AF_INET` and `AF_INET6` sockets
  can be created, bound and configured. Connecting or sending finds no
  route (`ENETUNREACH`), and accepting or receiving waits (or gives
  `EAGAIN`). `flock` always succeeds.
  `mount`, `pivot_root`, namespaces, users, groups, limits and priorities are
  accepted and not modeled; `reboot` ends the run.
- **SELinux labels without a policy**: `getxattr("security.selinux")` gives
  programs `<name>_exec` and other files `system_file`, and selinuxfs
  `create` maps `<name>_exec` to domain `<name>`, as Android's policy does.
- **`signalfd` and `waitid`**, which `init` uses to reap its services.
- **Shared file mappings**: `MAP_SHARED` mappings of a file share one set of
  pages between processes (`init` writes the property areas through them).
- **Bound datagram sockets** (`logd`'s `/dev/socket/logdw`), **binderfs**
  device paths, the in-kernel low-memory-killer tunables `lmkd` falls back
  to, and preemption that also counts instructions run between syscalls.
- **Board properties**: HyperFluid's ODM properties are added after the
  image's ODM `build.prop`: `ro.apex.updatable=false` (the APEXes are
  already extracted and there are no loop or device-mapper devices) and
  `ro.crypto.state=unencrypted` (`/data` is a plain directory).
- **Android's own `logd`'s messages** are printed too (warnings and worse,
  or everything with `HF_LOGCAT=1`), as they are sent to it.

Android's allocator reserves about 8 GiB of address space at startup; with
paged memory that costs nothing, and a program starts in about 0.25 s.

What HyperFluid provides in place of Android's `init` and kernel services
(with a guest root):

- **System properties.** The image's `build.prop` files are loaded in
  `init`'s order, and `init`'s derived values are added (`ro.product.*`,
  CPU ABI lists, `ro.build.fingerprint`). The result goes in a shared area in
  bionic's own format, which every process maps read-only from
  `/dev/__properties__`. `setprop` goes through `/dev/socket/property_service`
  (`PROP_MSG_SETPROP2`), answered between syscalls: values are updated in
  place with bionic's serial protocol, `ro.*` properties can't be changed, and
  property waiters are woken.
- **Logging.** A log daemon on `/dev/socket/logdw` prints liblog's messages
  logcat-style to stderr: warnings and worse, or everything with `HF_LOGCAT=1`.
  `/dev/kmsg` (the kernel log, which `servicemanager` and `init` write to) is
  printed as `[kmsg] ...`.
- **SELinux, without a policy.** A permissive selinuxfs at `/sys/fs/selinux`
  (`statfs` magic, a mappable `status` page, `enforce`, `deny_unknown`), and
  security contexts in `/proc/<pid>/attr/current`. With no classes defined and
  `deny_unknown` at 0, libselinux allows every access check.
- **`/proc/<pid>/maps`** (mappings remember the file they map),
  `/proc/self/cmdline`, and inert `AF_NETLINK` sockets.
- With `--strace`, `openat` shows its path, and a program that aborts itself
  or faults prints a frame-pointer backtrace as `library+offset`.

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

## Linux process layer

- **Filesystem:** `--root DIR` makes a host folder the guest's `/`. Guest paths
  can never reach outside it: `..` stops at the root, symlinks are resolved
  by HyperFluid inside the guest (an absolute target means the guest's `/`;
  Windows junctions count as links), and a name that is a path to the host
  (`C:`, `a\b`, `a:stream`) does not exist. `/dev/null`, `/dev/zero` and
  `/dev/urandom` are virtual. Supported: `openat`, `close`, `read(v)`,
  `write(v)`, `pread64`/`pwrite64`, `lseek`, `fstat`/`newfstatat`,
  `getdents64`, `mkdirat`, `unlinkat`, `renameat(2)`, `ftruncate`, `fsync`,
  `faccessat`, `chdir`/`getcwd`, `dup`/`dup3`/`fcntl`, `readlinkat`
  (`/proc/self/exe` and real symlinks), `symlinkat`, `linkat`, `pipe2`,
  `ppoll`/`pselect6` (pipes block; files are always ready). Permissions are
  not modeled yet.
- **Memory:** a 48-bit address space of mappings. `brk`, anonymous and
  file-backed `mmap` (regular files are copied in; `MAP_SHARED` writes to them
  are not written back yet), `munmap` (freed space is reused: holes are merged
  and handed out again), `mremap` (shrink, grow or move, moving the pages
  themselves; `MREMAP_FIXED`), `mprotect` (enforced: a store to a read-only
  page, a load from a `PROT_NONE` one or a jump into non-executable memory is
  a `SIGSEGV`), `madvise(MADV_DONTNEED)`. ELF segments are mapped with their
  own permissions. Pages exist only once written, so a multi-GiB `PROT_NONE`
  reservation costs nothing; `fork` shares pages copy-on-write. Top Byte
  Ignore as on Linux: data addresses' top byte is a tag (Android tags heap
  pointers). A signal-return trampoline page stands in for the vDSO's.
- **Shared memory:** `MAP_SHARED | MAP_ANONYMOUS` (shared with children),
  `memfd_create` (read/write/`pread`/`ftruncate`, seals via `F_ADD_SEALS`), and
  Android's `/dev/ashmem` (`ASHMEM_SET_NAME`/`SET_SIZE`/pinning ioctls), all
  mappable `MAP_SHARED` in any process the descriptor reaches, by `fork` or by
  `SCM_RIGHTS`. Every mapping of an object uses the object's own pages, so
  writes are seen at once by every process. Futexes in shared memory wake
  waiters in other processes, and atomics hold up across process switches.
- **Threads:** `clone` with `CLONE_VM` (TLS, set/clear child tid), `futex`
  (wait, wake, bitset, requeue), `sched_yield`, `exit` vs `exit_group`.
  Threads run one at a time, switching every 20,000 instructions or when
  they block, so runs are deterministic and reproducible.
- **Processes:** `fork` (and `vfork`, as a copy), `execve` (ELF and `#!`
  scripts; close-on-exec honored), `wait4` (incl. `WNOHANG`), `getppid`.
  Each process has its own memory and file table; `fork` copies only the
  pages that were written. Processes are scheduled like threads. Reading an
  empty pipe, writing a full one or waiting for a running child blocks the
  thread, and the syscall reruns once it can make progress. Writing to a
  pipe with no readers raises SIGPIPE. A crash in a child kills only that
  child (SIGSEGV/SIGILL), as on Linux.
- **Dynamic linking:** a program with `PT_INTERP` (e.g. `/system/bin/linker64`)
  gets its interpreter loaded from the guest root, with `AT_BASE`/`AT_ENTRY`
  set as Linux does; the dynamic linker then maps the libraries itself.
  Verified with musl's `ld-musl-aarch64.so.1` (Alpine Linux).
- **Signals:** handlers run with a real arm64 `rt_sigframe` (siginfo,
  ucontext with all registers and FP/SIMD state), `rt_sigreturn`, per-thread
  masks, `rt_sigprocmask`, `rt_sigpending`, `rt_sigsuspend`, `sigaltstack`
  with `SA_ONSTACK`, `SA_RESTART`/`SA_NODEFER`/`SA_RESETHAND`. A signal
  interrupts a blocking call (EINTR, or a rerun with `SA_RESTART`). CPU
  faults go to SIGSEGV/SIGILL/SIGBUS handlers with the fault address, and a
  handler can resume (Android's runtime relies on this). SIGCHLD reaches
  parents; SIGPIPE, `kill`, `tgkill` and default actions behave as on Linux.
- **Time is virtual:** the clock advances 10 ns per guest instruction and,
  when every thread is waiting, jumps straight to the next deadline (a sleep,
  a timeout, a timer, an alarm). `sleep 3600` returns at once, `timeout 1`
  still cuts a busy loop after one (virtual) second, and every run sees the
  same clock. `clock_gettime`/`gettimeofday` (CLOCK_REALTIME = real start
  time + virtual time), `nanosleep`, `clock_nanosleep`, futex timeouts,
  `setitimer`/`getitimer` (SIGALRM).
- **Event loops:** `eventfd2` (incl. semaphore mode), `timerfd_create`/
  `settime`/`gettime` (one-shot and periodic, absolute or relative),
  `epoll_create1`/`ctl`/`pwait`/`pwait2` (level- and edge-triggered,
  `EPOLLONESHOT`, nested epolls, timers inside epoll). This is what
  Android's `Looper` is built on.
- **Unix-domain sockets:** `socketpair`, `socket`/`bind`/`listen`/`connect`/
  `accept4` on path and abstract (`@name`) addresses, stream, seqpacket and
  datagram pairs (message boundaries kept), `send`/`recv` and their
  `to`/`from`/`msg` forms (`MSG_DONTWAIT`, `MSG_NOSIGNAL`), `shutdown`,
  `getsockname`/`getpeername`, common socket options and `SO_PEERCRED`.
  Descriptors pass between processes (`SCM_RIGHTS`, incl. `MSG_CMSG_CLOEXEC`
  and `MSG_CTRUNC`), as Android services do to share pipes and memory;
  `MSG_PEEK` and `FIONREAD`/`FIONBIO` work. Not yet: `SCM_CREDENTIALS`,
  internet sockets.
- **Binder** (`/dev/binder`, `/dev/hwbinder`, `/dev/vndbinder`, each with its
  own context manager): `BINDER_WRITE_READ` with transactions, one-way calls,
  replies and nested calls (a call back into a waiting process goes to the
  thread that waits), object translation (a local object becomes a handle in
  the receiver and turns back into the object at its owner), descriptors
  (`BINDER_TYPE_FD`, fd arrays), scatter-gather buffers (`BINDER_TYPE_PTR`,
  with parent fix-ups), strong/weak refcounts with `BR_INCREFS`/`BR_ACQUIRE`/
  `BR_RELEASE`/`BR_DECREFS` to the owner, death notifications, `BR_DEAD_REPLY`
  when a process dies mid-call, looper threads, `BINDER_SET_CONTEXT_MGR(_EXT)`
  with a security context, and `poll`/`epoll` on the device. Transactions
  are copied straight into the receiver's `mmap` of the device. Not yet:
  `BR_SPAWN_LOOPER`, freezing, priority inheritance.
- **Android bits:** see the Android section above for the services; also
  `statfs`/`fstatfs`, the scheduler-policy calls,
  `readlink` of `/proc/self/{exe,fd/N}`, `chmod`/`chown` family (accepted; the
  host keeps no Linux modes), `capget`/`capset`, `rt_tgsigqueueinfo`,
  `prctl(PR_{SET,GET}_TAGGED_ADDR_CTRL)`, pipe-size `fcntl`s.
- **Other:** `uname`, `getrandom`, `sysinfo`, `prlimit64`,
  ids, `set_robust_list`, `umask`, process groups (stubbed). Unknown
  syscalls return `ENOSYS`; run with `--strace` to see them.

## Usage

```powershell
cargo test
cargo run --release -p hf-cli -- bench
cargo run --release -p hf-cli -- run crates/hf-core/tests/fixtures/fpsimd.elf
cargo run --release -p hf-cli -- run crates/hf-core/tests/fixtures/selftest.elf --strace -- hello
cargo run --release -p hf-cli -- run --root some/folder crates/hf-core/tests/fixtures/posix.elf
```

`hf run` takes an AArch64 ELF executable (static, static-PIE or dynamically
linked), or a raw little-endian image with `--base ADDR`. With `--root DIR`,
the program may also be a guest path such as `/bin/sh`. Arguments after `--`
are passed to the guest.

Run Alpine's BusyBox (after `./guest/fetch-alpine.sh`):

```sh
hf run --root /path/to/alpine-root /bin/sh -- -c 'ls /bin | wc -l; echo hi | tr a-z A-Z'
```

Run Android's toybox (after `./guest/fetch-android.sh`):

```sh
hf run --root /path/to/android-root /system/bin/sh -- -c 'ls /system/bin | wc -l'
```

Look inside Android images: `hf image` reads GPT disks, dynamic partitions
(`super`, LP metadata), Android sparse images, ext4 (extents, block maps,
inline data, htree directories read linearly) and APEX packages (their
uncompressed `apex_payload.img`):

```sh
hf image system.img                                  # list partitions
hf image system.img --part system ls /system/bin     # list a directory
hf image system.img --part vendor extract / out/vendor
hf image com.android.runtime.apex extract / out/apex/com.android.runtime
hf image com.android.art.capex decompress out/com.android.art.apex
```

`decompress` inflates a compressed APEX's `original_apex` (DEFLATE,
decoded by HyperFluid itself).

Where the host can't create symlinks (Windows without Developer Mode),
`extract` writes them to a `.symlinks` table that HyperFluid's file system
reads (and guest `symlink()` calls fall back to).

To rebuild the guest programs (needs
`rustup target add aarch64-unknown-none-softfloat aarch64-unknown-none`):

```sh
./guest/build.sh
```

## Performance

`hf bench` runs 1 billion guest instructions in a tight ALU loop. The
first-pass interpreter does roughly **60-110 MIPS** in a release build on the
development machine (the numbers vary with machine load). Next steps for speed:

- Basic-block decoding with direct block chaining (no per-instruction cache lookup)
- Lazy flag evaluation
- Threaded dispatch, then a baseline JIT for hot blocks
