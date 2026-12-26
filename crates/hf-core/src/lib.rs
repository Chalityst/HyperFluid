//! Hyperfluid core: an AArch64 CPU emulator built for speed.
//!
//! Layout:
//! - [`decode`]: instruction bits -> compact [`decode::Op`]
//! - [`machine`]: CPU state, per-page decoded-instruction cache, interpreter loop
//! - [`memory`]: guest RAM
//! - [`elf`]: ELF64 executable loader
//! - [`linux`]: Linux user-mode process: syscalls, threads, futexes, dynamic-linker loading
//! - [`vfs`]: guest filesystem and file descriptors
//! - [`asm`]: small encoder used by tests and benchmarks
//! - [`bpf`], [`cgroup`], [`netfilter`]: kernel interfaces Android's boot uses
//! - [`inflate`]: DEFLATE, for compressed APEX packages

pub mod asm;
pub mod bits;
pub mod bpf;
pub mod bt;
pub mod cgroup;
pub mod decode;
pub mod desktop;
pub mod device;
pub mod elf;
pub mod erofs;
pub mod ext4;
#[cfg(windows)]
pub mod frame;
pub mod frames;
pub mod fuse;
pub mod gpt;
pub mod hv;
pub mod x86abi;
pub mod binder;
pub mod inflate;
pub mod inet;
pub mod input;
pub mod snd;
mod top;
pub mod ipc;
pub mod jit;
pub mod kconfig;
pub mod keymap;
pub mod linux;
pub mod logd;
pub mod loopdev;
pub mod machine;
pub mod memory;
pub mod gles;
pub mod gles_table;
pub mod gpu;
pub mod hostgl;
pub mod netfilter;
pub mod netlink;
pub mod pack;
pub mod paint;
pub mod png;
pub mod props;
pub mod shaders;
pub mod signal;
pub mod simd;
pub mod vdso;
pub mod vfs;
pub mod vk;
pub mod waits;
pub mod watch;
#[cfg(windows)]
pub mod linuxvm;
pub mod whp;

pub use machine::{Cpu, Exit, Fault, Machine};
pub use memory::Memory;

/// Build a machine with `mem_size` bytes of RAM at `base`, load `code` there,
/// point PC at it and put SP at the top of RAM.
pub fn boot_raw(base: u64, mem_size: usize, code: &[u8]) -> Result<Machine, u64> {
    let mut m = Machine::new(Memory::new(base, mem_size));
    m.load(base, code)?;
    m.cpu.pc = base;
    m.cpu.set_sp((base + mem_size as u64) & !0xf);
    Ok(m)
}
