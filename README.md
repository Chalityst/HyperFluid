# HyperFluid

A high-performance Android emulator written from scratch in Rust.

> Status: **prototype.** On Windows, HyperFluid boots Google's x86-64
> Android 17 and Android 14 emulator images to its own home screen: Android's
> `init`, `zygote`, `system_server` and SystemUI run at near-native speed
> on the Windows Hypervisor Platform, and draw through the host's GPU.
>
> There are two kinds of phone. A **light** one runs Android 17 on Google's
> own Linux kernel, in a virtual machine whose devices are HyperFluid's: it
> starts faster and leaves room for several at once. In a **classic** one
> there is no Linux kernel: HyperFluid itself answers every system call.
>
> **You can use it with the mouse and keyboard**, as a phone or as a desktop
> with apps in windows, both with HyperFluid's own look, and it is on the
> internet and plays sound. **HyperFluid Manager** makes and starts as many
> separate phones as you like. ARM64 programs run too, through HyperFluid's own
> CPU core and JIT, and light phones run ARM64 apps with the translator in
> Google's image.

| Works | Not yet |
|---|---|
| Android 17 (light and classic) and 14 (classic), x86-64, with mouse and keyboard, and keys that act as fingers | Game controllers |
| HyperFluid's own home screen, app drawer and look; a desktop mode with a taskbar and apps in windows | |
| Google's own apps, from its Google Play image: Clock, Files, Photos, Chrome and Play Store open | Installing from the store is untested |
| Internet over IPv4, through the PC's connection | IPv6, connections from outside to the phone, per-app network limits |
| Several separate phones, made and started with HyperFluid Manager; four light ones at once on a 6-core PC | |
| Shared storage: Files and Gallery | SD cards, USB drives |
| OpenGL ES 3.0 on the host GPU, through ANGLE; first Vulkan apps (`HF_VULKAN=1`, off by default) | Vulkan games, hardware video decoding |
| Sound, through the PC's speakers | Microphone (apps record silence) |
| Java apps and system services, Binder, SELinux (enforcing on light phones, permissive on classic ones) | Camera; sensors other than motion (light phones only) |
| Bluetooth turns on (classic; a virtual controller, no radio) | Real Bluetooth devices |
| ARM64 Linux and Android command-line programs, with a JIT; ARM64 apps on light phones (tested with one small app) | 32-bit ARM apps |
| Installing apps from the PC: `.apk`, `.apks`, `.xapk`, `.apkm` (light) | Game data (`.obb`) inside an `.xapk` |
| 30 to 240 frames a second (120 measured), a frame counter, other screen sizes and shapes | |
| Up to 4 processor cores (light) | Several cores on classic phones |

## Why from scratch

Android apps are ARM64 Linux processes. HyperFluid builds up in layers so each
one can be measured and optimized on its own:

1. **CPU core**: AArch64 decoder plus a cached-decode interpreter *(integer, floating point and NEON done, incl. CRC32 and PMULL; half precision and the AES/SHA crypto instructions to do)*
2. **Linux user mode**: run bionic/Android ELF binaries directly by emulating syscalls (like `qemu-user`)
   *(in progress: ELF loading incl. dynamic linker, files, symlinks, pipes, poll, threads, futexes, fork/exec/wait, signal handlers, virtual time, eventfd/timerfd/epoll and Unix sockets with descriptor passing, shared memory (memfd, ashmem, MAP_SHARED), paged memory with copy-on-write fork and enforced mprotect, and the Binder driver and internet sockets work)*
3. **JIT**: translate hot basic blocks to host x86-64 code *(done for ARM64
   guests on x86-64 hosts)*
4. **Hypervisor**: run x86-64 Android's code directly on the processor
   *(done on Windows: with HyperFluid's own Linux layer on one virtual
   processor, or with a real Linux kernel on several)*
5. **Android**: bionic, the linker, ART, Binder, the services and the GPU
   *(boots to the home screen and takes input, is online and has sound)*
6. **Google services**: run apps that depend on Google Play Services (sign-in,
   push notifications via FCM, Maps, location, in-app billing, Play Integrity).
   Google's own GMS apps can't be bundled without a license from Google, so
   the plan has two routes: [microG](https://microg.org/) (open-source
   GMS replacement, shipped by default) and user-installed Google Play packages.
7. **HyperFluid's own interface**: a phone and a desktop *(both work; see
   `shell/`)*

## Layout

```
crates/
  hf-core/   the emulator:
             cpu         machine.rs decode.rs simd.rs jit.rs (ARM64), hv.rs whp.rs gpt.rs (x86-64, hypervisor)
             memory      memory.rs frames.rs
             Linux       linux.rs signal.rs waits.rs ipc.rs vfs.rs pack.rs cgroup.rs bpf.rs netfilter.rs vdso.rs
             Android     binder.rs props.rs logd.rs device.rs (the phone's identity and screen)
             devices     gpu.rs gles.rs hostgl.rs (graphics), bt.rs (Bluetooth), inet.rs netlink.rs (network), snd.rs (sound)
             light phones  linuxvm.rs and linuxvm/: the computer a real Linux kernel sees
                         (disks, screen, touch, network, sound), a phone's disks, HyperFluid's files
             images      gpt, dynamic partitions, sparse, ext4 and APEX readers
  hf-cli/    `hf` binary: run programs, look inside Android images, benchmark
  hf-manager/  HyperFluid Manager: makes, sets up and starts instances
shell/       HyperFluid's interface for Android, built by two scripts:
             src/        the home screens: phone, and desktop with its taskbar
             role/       makes the desktop Android's app for recent apps
             overlays/   the look of Android's own apps, Settings and SystemUI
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
- ARM64 guest runs are deterministic: the random seed and the virtual counter
  (`CNTVCT_EL0`, which counts retired instructions) don't depend on the host.
- Floating point follows Arm rules where they differ from x86: the default
  NaN is positive (`0x7ff8...`, x86 gives `0xfff8...`), NaN propagation order,
  signed-zero min/max, and saturating float-to-int conversion.

## Running Android on Windows

Needs 64-bit Windows with the **Windows Hypervisor Platform** feature turned
on ("Turn Windows features on or off") and virtualization enabled in the
firmware. `hf hv` checks it, and measures what each step of leaving and
entering the virtual machine costs.

### Light phones

These run Google's image as it is, with the Linux kernel in it. There is
nothing to unpack:

1. Get the *Google Play* x86-64 emulator image of Android 17
   (`x86_64-37.2_r08.zip`), under the Android SDK License Agreement, and unzip
   it. The folder with `system.img` and `kernel-ranchu` in it is the image.
   (Other images are untested.) Images are never part of this repository.
2. Get ANGLE and build HyperFluid's interface: steps 2 and 3 of the classic
   phones, below.
3. Start one from HyperFluid Manager, or:

```powershell
$env:HF_ANGLE_DIR = "C:\path\to\angle"
hf linux --image C:/path/to/x86_64 --phone C:/phones/first --light
```

`--phone` is the folder with the phone's own disks, made if it isn't there.
They can grow to 16 GB and take only the room that Android has written to:
about 1 GB after the first start. Two phones can't use one folder at a time.

`--light` gives the phone 4 processors (2 on a PC with fewer than 4), 1.5 GB of
memory and a 720x1560 screen. `--cpus` (4 at most so far tried), `--mb` (3000 at most) and `HF_SCREEN`
choose others.
With 2 GB (`--mb 2048`) it is smoother just after the start: about a quarter
more frames in the first ten seconds, when Google's programs all start.

Measured on an Intel Core i5-8400T (6 cores) with 24 GB:

| | Light phone |
|---|---|
| First start | 50-60 s |
| Later starts | 17-18 s; two started together, 25 s; the last of four together, 45-50 s (measured with 2 processors each) |
| Memory taken from the PC | 1.8 GB |
| Processor, when nothing happens | about 0.1 of a core, once Android has settled (a minute or two after a start, longer on a new phone) |

Closing the window has Linux write everything to its disks first. With
`HF_KEEP=1`, as HyperFluid Manager starts them, the phone is then paused
rather than turned off: its processors and its time stand still, and it is
back within a tenth of a second. It keeps its memory meanwhile, and what was
saved survives if the PC is turned off.

### Classic phones

1. Get Google's x86-64 emulator image of Android 17 (`x86_64-37.2_r08.zip`)
   or 14 (`x86_64-34_r04.zip`), under the Android SDK License Agreement, and
   extract its partitions and APEXes with `hf image`, the way
   `guest/fetch-android.sh` does for the ARM64 image (there is no script for
   the x86-64 one yet). Images are never part of this repository. Android 17's
   *Google Play* image has Google's current apps (Chrome, Photos, Play Store);
   the default one has Android's plain sample apps.
2. For graphics, HyperFluid loads ANGLE's `libEGL.dll` and `libGLESv2.dll`
   from the folder in `HF_ANGLE_DIR`, or from beside `hf.exe`. They are not
   included. Without them nothing is drawn.
3. For HyperFluid's interface, build `shell/` (below). Without it Android
   shows its own.
4. Boot:

```powershell
$env:HF_ANGLE_DIR = "C:\path\to\angle"
hf run --root C:/path/to/android-x86-root /system/bin/init -- second_stage
```

The first boot with an image also copies the system files it uses into one
file, `.hfpack`, in the image's folder (about 1.2 GB). Later boots read that
file, which is much faster on Windows than opening thousands of small ones.
It is safe to delete while HyperFluid isn't running.

Compiled shaders are kept too, in `.hfshaders` in the folder with the phone's
own files (when `HF_DATA` names one, as HyperFluid Manager does), so a program's
shaders are compiled only the first time. It is safe to delete as well.

### HyperFluid Manager

`hf-manager.exe`, beside `hf.exe`, makes instances (separate phones) and
starts them, without a command line:

- For each: light or classic, a name, CPU cores, memory, graphics card, and
  phone or desktop mode. Changes count once you press **Save**. A phone stays light or
  classic for good, because the two keep their files differently. Classic
  ones run on one core in this version, so a higher number is only remembered.
- **Start phone** or **Start desktop** turns one on in that mode.
- **Screen**: how many pixels (fast, sharp, 2K, 4K or your own), its shape, the
  size of text, frames per second, a frame counter, and VSync.
- **Graphics card**: which one draws, and Vulkan for apps (light phones; off
  unless you turn it on).
- **Phone model**: which phone apps see: several of Samsung's, or one of Google,
  Xiaomi or OnePlus.
- **Eco**, **Balanced** and **High performance** set cores, memory, frames and
  pixels in one go.
- Closing a light phone's window pauses it, and **Open** has it back at once.
  **Stop** turns it off. *Name and mode* can have closing turn it off too.
- The dashboard shows how much memory and processor each one uses.
- Light ones share Google's image, classic ones its unpacked files. Both are
  chosen once in Settings, as is ANGLE's folder; folders named `image`,
  `android` and `angle` beside the program are found by themselves.
- Each has its own apps, accounts and files, and several can run at once.
  Deleting one moves it to the Recycle Bin.
- They are kept in a folder named `home` beside the program if there is one,
  or else in `%LOCALAPPDATA%\HyperFluid`. `HF_MANAGER_HOME` names another.

`make-app.py` puts everything a light phone needs into one folder, with
`HyperFluid.exe` to open: the programs, Google's image, ANGLE and the
interface. Move the folder as you like. Run it again to update the app: its
phones are kept. It is for your own PC: Google's image may not be passed on.

An instance's first start takes longer, as on a new phone. Without the
manager, for a classic phone, `HF_DATA=<folder>` keeps a run's own files in that folder instead of
the image's.

### Using it

| In the window | Phone mode | Desktop mode |
|---|---|---|
| Left button | A finger: tap, drag, swipe | The mouse |
| Right button | Back | The right button |
| Middle button | Home | The middle button |
| Wheel | Drags the page | Scrolls |
| Esc | Back | Back |
| Other keys | Typed, by Android's keyboard layout | The same |

The strip beside the screen has Back, Home and Recent apps at its bottom. Above
are, for light phones, Send files, Shake, Rotate, Mouse and keyboard for games,
and Desktop or Phone mode; and, in phone mode, Keys as touch. The menu (...)
has the rest.

- **Install an app**: drop its file on the window's frame, or use the Send
  button. Google's Play Protect may ask about it on the phone's screen. Parts
  of an app in one file (`.apks`, `.xapk`, `.apkm`) are installed together.
- **Mouse and keyboard for games** gives an app that supports them the PC's
  own: free mouse movement, all buttons, and Esc as Esc. The right Ctrl key
  gives the mouse back. Apps that don't take the mouse over show no pointer.

- **Files to the phone**: the Send button, or drop them on the window's
  frame. They go to the phone's Downloads.
- **Files from the phone**: Share, then "Send to PC". They go to
  `Downloads\HyperFluid` on the PC, marked as downloads, and are never opened
  by themselves.
- **Screenshot**: saved in `Pictures\HyperFluid`.
- **Rotate** turns the phone on its side; apps that can, follow.
- **Keys as touch** is for games: *Edit keys as touch* in the menu puts keys on
  the picture. A *key* holds a finger down where it is, a *stick* is pushed by
  four keys, and *look* lets the mouse look around until its key is pressed
  again. They are kept in `keymap.txt` beside the phone's disks; the button
  switches them on and off. (The left mouse button can be a key too: write
  `tap 272 <x> <y>` in that file.)
- **Desktop mode** and **Phone mode** (a button beside the screen, "Desktop" on
  the phone's home screen, "Phone mode" in the desktop's apps panel) restart a light phone in the other mode,
  for this run: Manager's own setting stays.

Closing the window ends the run (or pauses it: see `HF_KEEP` above). While the window is open, a classic phone's clock
keeps time with the PC's.

`HF_MODE=desktop` starts a 1920x1080 desktop instead of a phone: apps open in
windows that move, resize, minimise and maximise. The first boot after
changing modes is slower, because Android looks at its packages again.

### HyperFluid's interface

Needs Python, a JDK, and the Android SDK's build tools and platform (their
folder goes in `HF_ANDROID_SDK`):

```powershell
python shell/build.py target/release/HyperFluidShell.apk
python shell/build_overlays.py target/release/HyperFluidTheme
```

Beside `hf.exe` they are found by themselves. The first script also writes
`HyperFluidDesktop.apk`. In desktop mode that file makes HyperFluid's home
screen Android's app for recent apps, and Android then lets it manage and
close other apps' windows and draw its taskbar above them. Without it there
is a desktop, but its taskbar can only open apps. Nothing is written into the
Android image: HyperFluid shows these files to Android as part of the system.

### The phone it presents

By default Android reports a **Samsung Galaxy S26 Ultra** (`SM-S948B`) with
a 1080x2340 screen: the phone's shape with 56% of its panel's 1440x3120
pixels. It calls itself "Galaxy S26 Ultra" until you name it otherwise.
Only the name and the screen are the phone's. The software stays
Google's Android, not One UI, and the build fingerprint stays the image's
own, so an app that looks closely can tell.

| Setting | Effect |
|---|---|
| `HF_DEVICE=<name>` | Another phone: `s25`, `s24ultra`, `a55`, `tabs9`, `pixel9pro`, `xiaomi14`, `oneplus12`; or `generic`, the image's own identity, 720x1280 |
| `HF_SCREEN=1440x3120@560` | Another screen: width x height @ dpi |
| `HF_FPS=120` | Frames a second, 15 to 240 (60 by default) |
| `HF_SHOW_FPS=1`, `HF_VSYNC=1` | Count the frames in the title; wait for the monitor |
| `HF_MODE=desktop` | A desktop: 1920x1080 landscape at 160 dpi, apps open in movable, resizable windows |
| `HF_NET=0` | No internet |
| `HF_SOUND=0` | No sound (`1`: also without a window) |
| `HF_SHELL=<file>` | HyperFluid's home screen (default: `HyperFluidShell.apk` beside the program; `0`: Android's own) |
| `HF_THEME=<folder>` | HyperFluid's look for Android itself, built by `shell/build_overlays.py` (default: `HyperFluidTheme` beside the program; `0`: Android's own look) |

### How light phones run

- The Linux kernel does what kernels do: system calls, page faults and
  switches between programs never leave the virtual machine. HyperFluid is
  only the computer around it: virtio disks, input, network, sound and sockets on a
  PCI bus, and the emulator's own graphics pipe, whose OpenGL ES calls go to
  the same renderer that classic phones use.
- HyperFluid's home screen, look and settings come in a `/product` partition
  made in memory. It lists the image's files and ours; the contents of the
  image's own are read from the image, which is never changed.
- Services that wait for chips this computer hasn't got (Bluetooth) are
  stopped, or they would keep a processor busy. A new phone still asks for the
  chip once a second in its first start; then the home screen has switched
  Bluetooth off.
- The network is a small router whose other side is ordinary Windows sockets,
  so nothing about the PC's network has to change.

### How classic phones run

- Android's programs run in ring 3 of a virtual machine that has **no kernel**.
  A `syscall` instruction leaves the machine, and HyperFluid's Linux layer
  answers it. All processes share one virtual processor and one host thread.
- Leaving and entering the machine costs about 8-10 us whatever is asked, so
  the design avoids exits: `clock_gettime` and the like are answered inside
  the guest (a vDSO), each page fault also maps its neighbours, and a thread
  switch exchanges vector registers inside the guest.
- Guest page tables are a cache of HyperFluid's own memory model, filled by
  page faults.
- A blocked thread is registered under what it waits for, so a switch only
  looks at threads whose wait may be over.
- Threads take turns of up to 2 ms. Those Android marks as urgent (sound,
  mostly) go first, and background ones (downloads, indexing) get one turn in
  nine while others are busy.
- The guest's clock counts the time its programs run, so it falls behind the
  PC's when it is busy. While sound plays it is kept on time.

### Settings for debugging

Most are for classic phones; `HF_DISPLAY`, `HF_SCREENSHOT` and the `HF_GPU_` ones
work for both. A light phone's kernel log is printed with
`--append loglevel=7`.

| Variable | Effect |
|---|---|
| `HF_LOGCAT=1` | Print all of Android's log, not just warnings |
| `HF_DISPLAY=0` | Don't open the window (the guest's clock then runs ahead when idle) |
| `HF_SCREENSHOT=file.bmp` | Save every frame shown there (slow) |
| `HF_VULKAN=1` | Vulkan for apps, on the PC's own Vulkan (light phones; an early version) |
| `HF_GPU_BACKEND=d3d11\|d3d9\|vulkan\|warp` | ANGLE's backend (`warp` needs no GPU) |
| `HF_GPU_CARD=<LUID in hex>` | The graphics card to use, with `d3d11` |
| `HF_HVSTATS=1` | Where the time went: exits, page faults, the costliest system calls |
| `HF_STALL_DUMP=1` | What every thread waits for, when Android's watchdog kills a process. Ctrl+F12 in the window prints it at any time |
| `HF_SCHED=check` | Check every thread switch against a full scan, and report a missed wakeup |
| `HF_SCHED=top` | Every five seconds, which threads used the time, and the longest turns |
| `HF_STATS=1` | Light phones: each second, frames drawn, the longest wait for one (pauses count too), and which drawing calls took the time; for each touch, how soon the next frame came and how many followed |
| `HF_SOUND=debug`, `HF_SOUND_FILE=<name>.wav` | How often a sound device ran out of frames; save what Android plays |
| `HF_STRACE=<text>`, `HF_BINDER_DEBUG=1`, `HF_BT=1` | Trace system calls of matching programs, Binder, Bluetooth commands |
| `HF_PACK=0`, `HF_VDSO=0`, `HF_FXSWAP=0`, `HF_FAULT_AROUND=1`, `HF_JIT=0`, `HF_POPULATE=0`, `HF_SHADER_CACHE=0` | Turn one optimization off |

### Known problems

- Light phones have no Bluetooth: it is switched off at each start, and
  switching it on in Settings does nothing useful. (It isn't hidden, because
  Google's sound page needs it to exist.)
- In desktop mode Android's own mouse pointer isn't drawn; the PC's is shown.
- On classic phones shared storage is the folder `data/media/0` in the guest's root. Any app that
  uses a file's path can reach every file there (Android's per-app rules only
  hold for apps that go through its media library), and a file saved by path is
  in Gallery only after Android's next scan.
- On Android 17 a window brought back from the taskbar may come back in the
  middle of the screen, and desktop icons are hidden while a window is open.
- For a minute or two after the home screen appears, Google's own background
  work keeps the processor busy, and apps open slowly. On classic phones a
  page change may then show a black screen for some seconds.
- There is no modem and no NFC chip, and Android is told so: Google's Phone and
  Messages apps can't call or text.
- On classic phones the desktop's own "Phone mode" and "Power" don't do
  anything.
- While the window is dragged, its picture stands still.
- A wallpaper that Android has saved from an earlier run stays.
- On Android 14 `devicelockcontroller` crashes twice per boot (it expects a
  service this image doesn't start). On both, the fingerprint service crashes
  once (no sensor).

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

### Android (ARM64)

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
  Threads run one at a time, switching when their time slice ends or when
  they block, so ARM64 runs are deterministic and reproducible.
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
  parents; SIGPIPE, `kill`, `tgkill` and default actions behave as on Linux,
  and a blocked signal stays pending for `rt_sigtimedwait`. x86-64 guests get
  x86-64 frames.
- **Time is virtual:** the clock advances 10 ns per guest instruction and,
  when every thread is waiting (and no window is open), jumps straight to the next deadline (a sleep,
  a timeout, a timer, an alarm). `sleep 3600` returns at once, `timeout 1`
  still cuts a busy loop after one (virtual) second, and every run sees the
  same clock. `clock_gettime`/`gettimeofday` (CLOCK_REALTIME = real start
  time + virtual time), `nanosleep`, `clock_nanosleep`, futex timeouts,
  `setitimer`/`getitimer` (SIGALRM), and POSIX timers (`timer_create`, to a
  process or a thread). For x86-64 guests the clock follows the processor's
  time while the guest runs.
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
  `MSG_PEEK`, `FIONREAD`/`FIONBIO` and `SCM_CREDENTIALS` work. Not yet:
  internet connections.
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
  are copied straight into the receiver's `mmap` of the device, one-way calls
  to an object stay in order, and pool threads are asked for with
  `BR_SPAWN_LOOPER`. Calls carry the caller's priority.
- **Android bits:** see the Android section above for the services; also
  `statfs`/`fstatfs`, thread priorities (nice and the real-time policies),
  `readlink` of `/proc/self/{exe,fd/N}`, `chmod`/`chown` family (accepted; the
  host keeps no Linux modes), `capget`/`capset`, `rt_tgsigqueueinfo`,
  `prctl(PR_{SET,GET}_TAGGED_ADDR_CTRL)`, pipe-size `fcntl`s.
- **`/proc` and `/sys`:** `/proc` lists every process, with `stat`, `status`,
  `cmdline`, `comm`, `maps`, `cgroup`, `oom_score_adj` and `task`; a minimal
  tracefs (tracing off), and the CPU topology.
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

`hf hv` tests the hypervisor and measures it. `hf run` takes an AArch64 or
(on Windows, with the hypervisor) x86-64 ELF executable (static, static-PIE or dynamically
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
inline data, htree directories read linearly), EROFS (with LZ4) and APEX packages (their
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

Measured on an i5-8400T (6 cores, no hyper-threading) with 24 GB of RAM:

- **Android boot** (x86-64, to `BOOT_COMPLETED`): **48 s** at best on a quiet
  PC. The first working boots took 129-146 s. Times vary a lot with what else
  the PC is doing: 48-83 s for the same program on the same day.
- **ARM64 code**: `hf bench` runs a tight loop of 1 billion instructions
  through the interpreter or the JIT (`HF_JIT=0` turns the JIT off).

In a 60-second stretch of guest time, about 45% of the real time is Android's
own code in the virtual machine. The rest is leaving and entering it, page
faults and answering system calls, file access above all. In order, next:

1. Fewer slow file calls and page faults.
2. Several virtual processors. Windows runs two of them truly in parallel;
   the Linux layer still has to learn to.
