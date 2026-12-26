//! Prototype: a real Linux kernel in the virtual machine (`hf linux`).
//!
//! Here HyperFluid is only the computer: processors, memory, a serial port
//! and an I/O APIC, disks ([`pci`]) and Android's emulator graphics
//! ([`goldfish`], [`vsock`]), touch and keys ([`input`]) and a network
//! ([`net`]). The guest's kernel does the rest, so system calls, page faults
//! and switches between programs never leave the virtual machine.
//!
//! `hf linux <kernel> [--initrd <file>] [--init <program>] [--cpus n]
//! [--mb n] [--light] [--append <text>] [--seconds n] [--populate]
//! [--disk <slot>:<file>] [--rodisk <slot>:<file>] [--bootconfig <file>]
//! [--picture <file.bmp>]`, or for a phone with its own disks in a folder
//! `hf linux --image <folder> --phone <folder> [--light] ...` ([`phone`])

use crate::whp::{reg, HostMem, Value, Vm, MAP_R, MAP_W, MAP_X};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::{Relaxed, SeqCst}};
use std::sync::Mutex;

mod goldfish;
mod input;
mod net;
mod pci;
mod phone;
mod product;
pub mod share;
mod sound;
mod vsock;

/// The guest's memory, for devices.
#[derive(Clone, Copy)]
pub struct Ram(*mut u8, u64);

// SAFETY: it outlives the threads that use it (see `main`); the guest
// writes to it at any time anyway, so it is only read and written whole.
unsafe impl Send for Ram {}
unsafe impl Sync for Ram {}

impl Ram {
    fn get<T: Copy + Default>(&self, at: u64) -> T {
        let n = std::mem::size_of::<T>() as u64;
        // SAFETY: inside the memory.
        if at <= self.1 - n { unsafe { (self.0.add(at as usize) as *const T).read_volatile() } } else { T::default() }
    }

    fn put<T: Copy>(&self, at: u64, v: T) {
        let n = std::mem::size_of::<T>() as u64;
        if at <= self.1 - n {
            // SAFETY: as above.
            unsafe { (self.0.add(at as usize) as *mut T).write_volatile(v) }
        }
    }

    #[allow(clippy::mut_from_ref)]
    fn bytes(&self, at: u64, len: usize) -> Option<&mut [u8]> {
        // SAFETY: as above; the guest gave this buffer to the device.
        at.checked_add(len as u64).filter(|e| *e <= self.1).map(|_| unsafe { std::slice::from_raw_parts_mut(self.0.add(at as usize), len) })
    }
}

/// Where things are in the guest's memory.
const PARAMS: u64 = 0x7000;
const GDT: u64 = 0x6000;
const CMDLINE: u64 = 0x2_0000;
const TABLES: u64 = 0x3_0000;
const RSDP: u64 = 0xe_0000;
const IOAPIC: u64 = 0xfec0_0000;
const COM1: u16 = 0x3f8;

/// Why processors stopped, counted (by exit reason).
static EXITS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

struct Args {
    kernel: String,
    initrd: Option<String>,
    init: Option<String>,
    append: String,
    cpus: u32,
    mb: u64,
    seconds: u64,
    /// Take all its memory from Windows at the start.
    populate: bool,
    /// PCI slot, file, read-only.
    disks: Vec<(u8, String, bool)>,
    /// Android's settings (`androidboot.x=y`), a file of lines.
    bootconfig: Option<String>,
    /// The same, as text.
    settings: String,
    /// A phone with its disks in a folder.
    phone: bool,
    /// Save the screen here at the end.
    picture: Option<String>,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut a = Args { kernel: String::new(), initrd: None, init: None, append: String::new(), cpus: 1, mb: 1024, seconds: 30, populate: false, disks: Vec::new(), bootconfig: None, settings: String::new(), phone: false, picture: None };
    let (mut image, mut phone) = (None, None);
    let mut it = args.iter();
    while let Some(k) = it.next() {
        let mut v = || it.next().cloned().ok_or(format!("{k} needs a value"));
        let num = |s: String| s.parse::<u64>().map_err(|e| format!("{s}: {e}"));
        match k.as_str() {
            "--initrd" => a.initrd = Some(v()?),
            "--init" => a.init = Some(v()?),
            // For many phones at once: less memory, four processors at most
            // (they start sooner than with two, and idle ones cost
            // nothing) and (unless told otherwise) a smaller screen of the same shape.
            "--light" => {
                (a.cpus, a.mb) = (light_processors(), 1536);
                if std::env::var_os("HF_SCREEN").is_none() && !crate::input::desktop() {
                    // SAFETY: no other thread runs yet.
                    unsafe { std::env::set_var("HF_SCREEN", "720x1560@280") };
                }
            }
            "--append" => a.append = v()?,
            "--cpus" => a.cpus = num(v()?)?.clamp(1, 16) as u32,
            "--mb" => a.mb = num(v()?)?.clamp(256, 3000),
            "--seconds" => a.seconds = num(v()?)?,
            "--disk" | "--rodisk" => {
                let d = v()?;
                let (slot, file) = d.split_once(':').ok_or("--disk <slot>:<file>")?;
                a.disks.push((num(slot.into())?.clamp(1, 31) as u8, file.into(), k == "--rodisk"));
            }
            "--image" => image = Some(v()?),
            "--phone" => phone = Some(v()?),
            "--bootconfig" => a.bootconfig = Some(v()?),
            "--picture" => a.picture = Some(v()?),
            "--populate" => a.populate = true,
            _ => a.kernel = k.clone(),
        }
    }
    if let Some(dir) = phone {
        let image = image.ok_or("--phone needs --image <folder with Google's image>")?;
        (a.phone, a.seconds) = (true, if args.iter().any(|k| k == "--seconds") { a.seconds } else { u64::MAX });
        phone::set_up(&mut a, image.as_ref(), dir.as_ref())?;
    }
    if a.kernel.is_empty() {
        return Err("which kernel? (hf linux <kernel> --init <program>)".into());
    }
    Ok(a)
}

/// An uncompressed initramfs with `program` as /init, and /dev.
fn initramfs(program: &[u8]) -> Vec<u8> {
    let mut o = Vec::new();
    let mut add = |name: &str, mode: u32, dev: (u32, u32), data: &[u8]| cpio(&mut o, name, mode, dev, data);
    add("dev", 0o040755, (0, 0), &[]);
    add("dev/kmsg", 0o020600, (1, 11), &[]);
    add("dev/console", 0o020600, (5, 1), &[]);
    add("init", 0o100755, (0, 0), program);
    add("TRAILER!!!", 0, (0, 0), &[]);
    o
}

/// One more file in an archive of start-up files.
fn cpio(o: &mut Vec<u8>, name: &str, mode: u32, dev: (u32, u32), data: &[u8]) {
    o.extend(format!("070701{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}", 0, mode, 0, 0, 1, 0, data.len(), 0, 0, dev.0, dev.1, name.len() + 1, 0).bytes());
    o.extend(name.bytes());
    o.push(0);
    o.resize(o.len().next_multiple_of(4), 0);
    o.extend(data);
    o.resize(o.len().next_multiple_of(4), 0);
}

/// An ACPI table: header, then `body`, with its checksum.
fn acpi(sig: &[u8; 4], rev: u8, body: &[u8]) -> Vec<u8> {
    let mut t = Vec::new();
    t.extend(sig);
    t.extend((36 + body.len() as u32).to_le_bytes());
    t.extend([rev, 0]);
    t.extend(b"HFLUIDHYPERFLU");
    t.extend(1u32.to_le_bytes());
    t.extend(b"HFLU");
    t.extend(1u32.to_le_bytes());
    t.extend(body);
    t[9] = 0u8.wrapping_sub(t.iter().fold(0, |a, b| a.wrapping_add(*b)));
    t
}

/// The tables that tell the kernel its processors and I/O APIC ("hardware
/// reduced": none of a PC's old parts).
fn acpi_tables(mem: &mut [u8], cpus: u32) {
    let mut at = RSDP + 0x40;
    let mut put = |t: Vec<u8>| {
        let here = at;
        mem[at as usize..at as usize + t.len()].copy_from_slice(&t);
        at = (at + t.len() as u64 + 15) & !15;
        here
    };
    let dsdt = put(acpi(b"DSDT", 2, &pci::acpi()));
    let mut fadt = vec![0u8; 276 - 36];
    fadt[112 - 36..116 - 36].copy_from_slice(&(1u32 << 20 | 1 << 10 | 1).to_le_bytes()); // HW_REDUCED_ACPI
    fadt[109 - 36] = 1 << 2; // no VGA
    fadt[131 - 36] = 5;
    fadt[140 - 36..148 - 36].copy_from_slice(&dsdt.to_le_bytes());
    let fadt = put(acpi(b"FACP", 6, &fadt));
    let mut madt = Vec::new();
    madt.extend(0xfee0_0000u32.to_le_bytes());
    madt.extend(0u32.to_le_bytes());
    for i in 0..cpus as u8 {
        madt.extend([0, 8, i, i, 1, 0, 0, 0]);
    }
    madt.extend([1, 12, 0, 0]);
    madt.extend((IOAPIC as u32).to_le_bytes());
    madt.extend(0u32.to_le_bytes());
    let madt = put(acpi(b"APIC", 5, &madt));
    let xsdt = put(acpi(b"XSDT", 1, &[fadt.to_le_bytes(), madt.to_le_bytes()].concat()));
    let mut r = Vec::new();
    r.extend(b"RSD PTR ");
    r.push(0);
    r.extend(b"HFLUID");
    r.push(2);
    r.extend(0u32.to_le_bytes());
    r.extend(36u32.to_le_bytes());
    r.extend(xsdt.to_le_bytes());
    r.extend([0; 4]);
    r[8] = 0u8.wrapping_sub(r[..20].iter().fold(0, |a, b| a.wrapping_add(*b)));
    r[32] = 0u8.wrapping_sub(r.iter().fold(0, |a, b| a.wrapping_add(*b)));
    mem[RSDP as usize..RSDP as usize + 36].copy_from_slice(&r);
}

/// A PC's clock (UTC): what register `k` holds, in decimal digits.
fn clock(k: u8) -> u8 {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, s) = (t / 86400, t % 86400);
    // The date, in years that start in March.
    let z = days + 719_468;
    let e = z % 146_097;
    let y = (e - e / 1460 + e / 36_524 - e / 146_096) / 365;
    let day = e - (365 * y + y / 4 - y / 100);
    let m = (5 * day + 2) / 153;
    let month = if m < 10 { m + 3 } else { m - 9 };
    let year = z / 146_097 * 400 + y + (month <= 2) as u64;
    let v = match k {
        0 => s % 60,
        2 => s / 60 % 60,
        4 => s / 3600,
        6 => (days + 4) % 7 + 1,
        7 => day - (153 * m + 2) / 5 + 1,
        8 => month,
        9 => year % 100,
        0x32 => year / 100,
        10 => return 0x26,
        11 => return 2, // 24 hours
        13 => return 0x80,
        _ => return 0,
    };
    (v / 10 * 16 + v % 10) as u8
}

/// Linux has said that all it had for the disks is written.
static SAVED: AtomicBool = AtomicBool::new(false);

/// Have Linux write everything down, and wait for it (10 s at most).
fn save(keyboard: &input::Feed) {
    SAVED.store(false, Relaxed);
    // (Key 5: let it say so. Then S.)
    keyboard.sysrq(6);
    keyboard.sysrq(31);
    let t = std::time::Instant::now();
    while !SAVED.load(Relaxed) && t.elapsed().as_secs() < 10 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if !SAVED.load(Relaxed) {
        println!("[hf] Linux didn't say that it had saved everything");
    }
}

/// Keeps the processors standing still between two instructions.
#[derive(Default)]
struct Hold {
    on: AtomicBool,
    /// How many stand.
    still: AtomicU32,
}

impl Hold {
    /// A processor is between instructions: stay there while told to.
    fn here(&self, off: &AtomicBool) {
        if self.on.load(SeqCst) {
            self.still.fetch_add(1, SeqCst);
            while self.on.load(SeqCst) && !off.load(Relaxed) {
                std::thread::park_timeout(std::time::Duration::from_secs(1));
            }
            self.still.fetch_sub(1, SeqCst);
        }
    }
}

/// Is a phone whose window is closed kept, to be there at once when it is
/// wanted again (`HF_KEEP=1`)?
fn keeps() -> bool {
    std::env::var("HF_KEEP").is_ok_and(|v| v == "1") && crate::frame::LIGHT.load(Relaxed)
}

/// Keep the phone until it is wanted, or is to end: its window is hidden,
/// its files are safe on the disk, and its processors and its time stand.
fn keep(vm: &Vm, cpus: u32, hold: &Hold, keyboard: &input::Feed, wake: impl Fn(), off: &AtomicBool) {
    use crate::frame::{KEPT, QUIT, WAKE};
    let begun = std::time::Instant::now();
    let nap = |ms| std::thread::sleep(std::time::Duration::from_millis(ms));
    let wanted = || WAKE.load(Relaxed) || QUIT.load(Relaxed) || off.load(Relaxed);
    crate::frame::hide();
    // (The PC may be turned off while it stands.)
    save(keyboard);
    if !wanted() {
        hold.on.store(true, SeqCst);
        while hold.still.load(SeqCst) < cpus && !off.load(Relaxed) {
            (0..cpus).for_each(|i| vm.processor(i).canceler().cancel());
            nap(1);
        }
        KEPT.store(true, SeqCst);
        let stopped = vm.stop_time();
        println!("[hf] kept, after {} ms{}", begun.elapsed().as_millis(), if stopped { "" } else { " (its time goes on)" });
        let t = std::time::Instant::now();
        while !wanted() {
            nap(15);
        }
        if stopped {
            vm.start_time();
        }
        KEPT.store(false, SeqCst);
        hold.on.store(false, SeqCst);
        wake();
        println!("[hf] goes on, after {:.1} s", t.elapsed().as_secs_f64());
        share::clock();
    }
    WAKE.store(false, Relaxed);
}

/// What the processors share: the serial port and the I/O APIC.
struct Devices {
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    div: [u8; 2],
    line: Vec<u8>,
    /// The clock's register that is selected.
    clock: u8,
    started: std::time::Instant,
}

impl Devices {
    fn read(&mut self, port: u16) -> u8 {
        if port == 0x71 {
            return clock(self.clock);
        }
        match port.wrapping_sub(COM1) {
            0 if self.lcr & 0x80 != 0 => self.div[0],
            1 if self.lcr & 0x80 != 0 => self.div[1],
            0 => 0,
            1 => self.ier,
            2 => 1,
            3 => self.lcr,
            4 => self.mcr,
            5 => 0x60,
            6 if self.mcr & 0x10 != 0 => (self.mcr & 2) << 3 | (self.mcr & 1) << 5 | (self.mcr & 0xc) << 4,
            6 => 0xb0,
            7 => self.scr,
            _ => 0xff,
        }
    }

    fn write(&mut self, port: u16, v: u8) {
        if port == 0x70 {
            self.clock = v & 0x7f;
        }
        match port.wrapping_sub(COM1) {
            0 if self.lcr & 0x80 != 0 => self.div[0] = v,
            1 if self.lcr & 0x80 != 0 => self.div[1] = v,
            0 if self.mcr & 0x10 != 0 => {}
            0 => {
                self.line.push(v);
                if v == b'\n' {
                    if self.line.windows(23).any(|w| w == b"Emergency Sync complete") {
                        SAVED.store(true, Relaxed);
                    }
                    let mut o = std::io::stdout().lock();
                    let _ = write!(o, "{:7.3} ", self.started.elapsed().as_secs_f64());
                    let _ = o.write_all(&self.line);
                    let _ = o.flush();
                    self.line.clear();
                }
            }
            1 => self.ier = v & 15,
            3 => self.lcr = v,
            4 => self.mcr = v,
            7 => self.scr = v,
            _ => {}
        }
    }
}

/// A `mov` between a register and memory, as kernels use for device
/// registers.
struct Mov {
    /// The register, or none if a constant is written.
    reg: Option<u32>,
    /// It is one of ah, ch, dh, bh.
    high: bool,
    constant: u64,
    /// Bytes in memory, and in the register that is read into.
    size: usize,
    into: usize,
    len: u64,
}

fn decode(b: &[u8]) -> Option<Mov> {
    let mut k = 0;
    let (mut rex, mut short) = (0, false);
    while b[k] == 0x66 {
        short = true;
        k += 1;
    }
    if b[k] & 0xf0 == 0x40 {
        rex = b[k];
        k += 1;
    }
    let wide = if rex & 8 != 0 { 8 } else if short { 2 } else { 4 };
    let (size, into) = match b[k] {
        0x88 | 0x8a | 0xc6 => (1, 1),
        0x89 | 0x8b | 0xc7 => (wide, wide),
        0x0f if b[k + 1] & 0xfe == 0xb6 => (1 + (b[k + 1] & 1) as usize, wide),
        _ => return None,
    };
    let op = b[k];
    k += if op == 0x0f { 2 } else { 1 };
    let m = b[k];
    k += 1;
    let (md, rm) = (m >> 6, m & 7);
    if rm == 4 {
        if md == 0 && b[k] & 7 == 5 {
            k += 4;
        }
        k += 1;
    } else if md == 0 && rm == 5 {
        k += 4;
    }
    k += [0, 1, 4, 0][md as usize];
    if op | 1 == 0xc7 {
        let n = size.min(4);
        let mut v = [0u8; 8];
        v[..n].copy_from_slice(b.get(k..k + n)?);
        let v = if size == 8 { i32::from_le_bytes(v[..4].try_into().unwrap()) as u64 } else { u64::from_le_bytes(v) };
        return Some(Mov { reg: None, high: false, constant: v, size, into, len: (k + n) as u64 });
    }
    let r = (rex as u32 & 4) << 1 | (m as u32 >> 3 & 7);
    let high = into == 1 && rex == 0 && r >= 4;
    Some(Mov { reg: Some(if high { r - 4 } else { r }), high, constant: 0, size, into, len: k as u64 })
}

/// How many processors a light phone gets on this PC.
fn light_processors() -> u32 {
    if std::thread::available_parallelism().map_or(1, |n| n.get()) < 4 { 2 } else { 4 }
}

/// One processor, until the computer is off.
fn processor(vm: &Vm, dev: &Mutex<Devices>, bus: &pci::Bus, gold: &goldfish::Devices, hold: &Hold, off: &AtomicBool) -> Result<(), String> {
    let mut c = Box::new([0u64; 32]);
    while !off.load(Relaxed) {
        hold.here(off);
        vm.run_raw(&mut c)?;
        // SAFETY: plain bytes of the same array.
        let b: [u8; 256] = unsafe { std::mem::transmute(*c) };
        let u32_at = |k: usize| u32::from_le_bytes(b[k..k + 4].try_into().unwrap());
        let u64_at = |k: usize| u64::from_le_bytes(b[k..k + 8].try_into().unwrap());
        let (rip, len) = (u64_at(32), (b[10] & 15) as u64);
        let reason = u32_at(0);
        EXITS[match reason {
            1 | 2 | 8 => reason as usize,
            0x2001 => 3,
            _ => 0,
        } % 8]
            .fetch_add(1, Relaxed);
        match reason {
            // An I/O port.
            2 => {
                let (how, port, rax) = (u32_at(68), u16::from_le_bytes([b[72], b[73]]), u64_at(80));
                let size = how >> 1 & 7;
                if how & 0x30 != 0 {
                    return Err(format!("string I/O on port {port:#x} at {rip:#x}"));
                }
                if how & 1 != 0 {
                    // Keyboard controller or reset register: the guest reboots.
                    if port == 0x64 && rax as u8 == 0xfe || port == 0xcf9 && rax & 4 != 0 {
                        off.store(true, Relaxed);
                        return Ok(());
                    }
                    match port {
                        0xcf8..0xd00 => bus.port_write(port, size as usize, rax as u32),
                        _ => dev.lock().unwrap().write(port, rax as u8),
                    }
                    vm.set(&[(reg::RIP, Value::u64(rip + len))])?;
                } else {
                    let v = match port {
                        0xcf8..0xd00 => bus.port_read(port, size as usize) as u64,
                        _ if port == 0x71 || (COM1..COM1 + 8).contains(&port) => dev.lock().unwrap().read(port) as u64,
                        _ => u32::MAX as u64,
                    };
                    let mask = if size == 4 { u32::MAX as u64 } else { (1 << (size * 8)) - 1 };
                    let rax = if size == 4 { v & mask } else { rax & !mask | v & mask };
                    vm.set(&[(reg::RIP, Value::u64(rip + len)), (reg::RAX, Value::u64(rax))])?;
                }
            }
            // Memory with nothing there: device registers.
            1 => {
                let gpa = u64_at(72);
                let n = (b[48] as usize).min(16);
                let Some(m) = (n > 2).then(|| b[52..68].to_vec()).and_then(|b| decode(&b)) else {
                    return Err(format!("access to {gpa:#x} at {rip:#x}: {:02x?}", &b[52..52 + n]));
                };
                let next = (reg::RIP, Value::u64(rip + m.len));
                let old = match m.reg {
                    Some(r) => vm.get(&[reg::RAX + r])?[0].0[0],
                    None => m.constant,
                };
                if u32_at(68) & 3 == 1 {
                    let v = if m.high { old >> 8 } else { old };
                    let v = if m.size == 8 { v } else { v & ((1 << (8 * m.size)) - 1) };
                    if !gold.write(gpa, v as u32) {
                        bus.write(gpa, m.size, v);
                    }
                    vm.set(&[next])?;
                } else {
                    let v = gold.read(gpa).map(|v| v as u64).or_else(|| bus.read(gpa, m.size)).unwrap_or(u64::MAX);
                    let v = match m.into {
                        1 if m.high => old & !0xff00 | (v & 0xff) << 8,
                        1 => old & !0xff | v & 0xff,
                        2 => old & !0xffff | v & 0xffff,
                        4 => v & 0xffff_ffff,
                        _ => v,
                    };
                    vm.set(&[next, (reg::RAX + m.reg.unwrap_or(0), Value::u64(v))])?;
                }
            }
            0x2001 => {}
            // Halted for good (else the hypervisor waits itself).
            8 => std::thread::sleep(std::time::Duration::from_millis(1)),
            _ => {
                let v = vm.get(&[reg::CR0, reg::CR2, reg::CR3, reg::CR4, reg::RSP, reg::RSI])?;
                return Err(format!("processor {} stopped: reason {reason:#x} at {rip:#x}, cr0 {:#x} cr2 {:#x} cr3 {:#x} cr4 {:#x} rsp {:#x} rsi {:#x}", vm.index(), v[0].0[0], v[1].0[0], v[2].0[0], v[3].0[0], v[4].0[0], v[5].0[0]));
            }
        }
    }
    Ok(())
}

/// Print the text around every `a|b|...` in memory: Android's log is there,
/// and this image gives no other way to it (`HF_FIND`).
fn find(mem: &[u8], what: &str) {
    let all: Vec<&[u8]> = what.split('|').map(str::as_bytes).collect();
    let mut seen = std::collections::HashSet::new();
    let mut k = 0;
    while k + 64 < mem.len() {
        let Some(w) = all.iter().find(|w| mem[k] == w[0] && mem[k..].starts_with(w)) else {
            k += 1;
            continue;
        };
        // (A log entry is a tag, a zero and the message.)
        let text = |p: &[u8]| (32..127).contains(&p[0]) || matches!(p[0], 9 | 10) || p[0] == 0 && p[1] != 0;
        let from = k - mem[k.saturating_sub(160)..k].array_windows::<2>().rev().take_while(|p| text(&p[..])).count();
        let end = k + mem[k..(k + 700).min(mem.len())].array_windows::<2>().take_while(|p| text(&p[..])).count();
        if seen.insert(&mem[from..end]) {
            println!("[find] {k:#x}: {}", String::from_utf8_lossy(&mem[from..end]).replace('\n', " / ").replace('\0', " | "));
        }
        k += w.len();
    }
}

pub fn main(args: &[String]) -> Result<(), String> {
    after();
    let a = parse(args)?;
    let file = |p: &str| std::fs::read(p).map_err(|e| format!("{p}: {e}"));
    let kernel = file(&a.kernel)?;
    if kernel.get(0x202..0x206) != Some(b"HdrS") || kernel[0x236] & 1 == 0 {
        return Err(format!("{}: not a 64-bit Linux kernel", a.kernel));
    }
    let initrd = match (&a.init, &a.initrd) {
        (Some(p), _) => initramfs(&file(p)?),
        (_, Some(p)) => file(p)?,
        _ => Vec::new(),
    };
    let mut initrd = initrd;
    // Android gets our settings, home screen and look besides its own files.
    let mut own = None;
    if let (Some(d), Some(with)) = (a.disks.iter().find(|d| d.0 == 3), product::ramdisk(&initrd)) {
        match product::disk(d.1.as_ref()) {
            Ok(p) => (own, initrd) = (Some(p), with),
            Err(e) => eprintln!("[hf] Android starts without HyperFluid's own files: {}: {e}", d.1),
        }
    }
    if a.bootconfig.is_some() || !a.settings.is_empty() {
        // Settings at the end of the initrd, as the kernel looks for them.
        let mut t = a.settings.clone().into_bytes();
        t.extend(a.bootconfig.as_ref().map(|p| file(p)).transpose()?.unwrap_or_default());
        t.retain(|c| *c != b'\r');
        t.push(0);
        while (initrd.len() + t.len()) % 4 != 0 {
            t.push(0);
        }
        let sum = t.iter().fold(0u32, |a, b| a.wrapping_add(*b as u32));
        initrd.extend(&t);
        initrd.extend((t.len() as u32).to_le_bytes());
        initrd.extend(sum.to_le_bytes());
        initrd.extend(b"#BOOTCONFIG\n");
    }
    let size = a.mb << 20;
    let started = std::time::Instant::now();
    let mut ram = HostMem::new(size as usize).ok_or("not enough memory")?;
    let mem = ram.bytes();
    let u32_of = |k: usize| u32::from_le_bytes(kernel[k..k + 4].try_into().unwrap());
    let load = u64::from_le_bytes(kernel[0x258..0x260].try_into().unwrap());
    let setup = (kernel[0x1f1] as usize + 1) * 512;
    let body = &kernel[setup..];
    mem[load as usize..load as usize + body.len()].copy_from_slice(body);
    let need = load + u32_of(0x260) as u64;
    let at = (size - initrd.len() as u64) & !0xfff;
    if at < need {
        return Err("too little memory for this kernel".into());
    }
    mem[at as usize..at as usize + initrd.len()].copy_from_slice(&initrd);
    // (The counter is right by itself. On a busy PC Linux's own check of it,
    // by counting ticks, fails: then its clock runs fast, up to twice.)
    let line = format!("console=ttyS0 8250.nr_uarts=1 panic=-1 reboot=k tsc=reliable {}\0", a.append);
    mem[CMDLINE as usize..CMDLINE as usize + line.len()].copy_from_slice(line.as_bytes());
    acpi_tables(mem, a.cpus);
    // The boot parameters ("zero page").
    let p = PARAMS as usize;
    let end = 0x202 + kernel[0x201] as usize;
    mem[p + 0x1f1..p + end].copy_from_slice(&kernel[0x1f1..end]);
    mem[p + 0x210] = 0xff;
    mem[p + 0x70..p + 0x78].copy_from_slice(&RSDP.to_le_bytes());
    mem[p + 0x218..p + 0x21c].copy_from_slice(&(at as u32).to_le_bytes());
    mem[p + 0x21c..p + 0x220].copy_from_slice(&(initrd.len() as u32).to_le_bytes());
    mem[p + 0x228..p + 0x22c].copy_from_slice(&(CMDLINE as u32).to_le_bytes());
    let areas = [(0u64, 0x9_f000u64, 1u32), (RSDP, 0x2_0000, 3), (0x10_0000, size - 0x10_0000, 1)];
    mem[p + 0x1e8] = areas.len() as u8;
    for (i, (base, len, kind)) in areas.iter().enumerate() {
        let e = p + 0x2d0 + i * 20;
        mem[e..e + 8].copy_from_slice(&base.to_le_bytes());
        mem[e + 8..e + 16].copy_from_slice(&len.to_le_bytes());
        mem[e + 16..e + 20].copy_from_slice(&kind.to_le_bytes());
    }
    // Segments, and page tables with addresses as they are (its own come soon).
    for (i, v) in [0u64, 0, 0x00af_9b00_0000_ffff, 0x00cf_9300_0000_ffff].iter().enumerate() {
        mem[GDT as usize + i * 8..][..8].copy_from_slice(&v.to_le_bytes());
    }
    let t = TABLES as usize;
    mem[t..t + 8].copy_from_slice(&(TABLES + 0x1000 | 3).to_le_bytes());
    for g in 0..4u64 {
        mem[t + 0x1000 + g as usize * 8..][..8].copy_from_slice(&(TABLES + 0x2000 + g * 0x1000 | 3).to_le_bytes());
        for i in 0..512u64 {
            mem[t + 0x2000 + (g * 512 + i) as usize * 8..][..8].copy_from_slice(&((g << 30 | i << 21) | 0x83).to_le_bytes());
        }
    }
    drop((kernel, initrd)); // (50 MB, in the guest now)

    // The counters' speeds, so that the kernel has nothing to measure.
    let (tsc, apic) = (Vm::capability(0x1004)?, Vm::capability(0x1005)?);
    // (Told as timer * n / d; the kernel multiplies kHz by n in 32 bits.)
    let most = u32::MAX as u64 / (apic / 1000) - 1;
    let (n, d) = (1..=most * apic / tsc)
        .map(|d| ((tsc as u128 * d as u128 + apic as u128 / 2) / apic as u128, d))
        .min_by_key(|&(n, d)| (n * apic as u128 * 1000 / d as u128).abs_diff(tsc as u128 * 1000))
        .ok_or("strange clock speeds")?;
    let cpuid = [(0x15, [d as u32, n as u32, apic as u32, 0]), (0x16, [(tsc / 1_000_000) as u32, (tsc / 1_000_000) as u32, 100, 0])];
    println!("[hf] counter {} MHz, timer {} MHz, {} processors, {} MB", tsc / 1_000_000, apic / 1_000_000, a.cpus, a.mb);
    let vm = Vm::computer(a.cpus, &cpuid)?;
    // SAFETY: `ram` lives until all processors have stopped.
    unsafe { vm.map(ram.ptr, 0, size, MAP_R | MAP_W | MAP_X)? };
    if a.populate {
        let t = std::time::Instant::now();
        let ok = (0..a.mb / 64).all(|i| vm.mapper().populate(i << 26, 1 << 26));
        println!("[hf] all memory taken in {} ms{}", t.elapsed().as_millis(), if ok { "" } else { " (not all)" });
    }
    let (code, data) = (Value::segment(0, 0xffff_ffff, 0x10, 0xa09b), Value::segment(0, 0xffff_ffff, 0x18, 0xc093));
    vm.set(&[
        (reg::CR0, Value::u64(0x8000_0011)),
        (reg::CR4, Value::u64(0x20)),
        (reg::EFER, Value::u64(0x500)),
        (reg::CR3, Value::u64(TABLES)),
        (reg::CS, code),
        (reg::DS, data),
        (reg::ES, data),
        (reg::SS, data),
        (reg::GDTR, Value::table(GDT, 31)),
        (reg::RFLAGS, Value::u64(2)),
        (reg::RSP, Value::u64(0x6000)),
        (reg::RSI, Value::u64(PARAMS)),
        (reg::RIP, Value::u64(load + 0x200)),
    ])?;
    let dev = Mutex::new(Devices { ier: 0, lcr: 0, mcr: 0, scr: 0, div: [0; 2], line: Vec::new(), clock: 0, started });
    let memory = Ram(ram.ptr, size);
    let mut devices = a.disks.iter().map(|(slot, path, ro)| pci::disk(*slot, path, *ro, memory, vm.interrupter())).collect::<Result<Vec<_>, _>>()?;
    if let Some((store, size)) = own {
        devices.push(pci::disk_of(product::SLOT, store, size, memory, vm.interrupter()));
    }
    let area = HostMem::new(goldfish::AREA_SIZE as usize).ok_or("not enough memory")?;
    // SAFETY: it is never given back.
    unsafe { vm.map(area.ptr, goldfish::AREA, goldfish::AREA_SIZE, MAP_R | MAP_W)? };
    let (hands, feeds): (Vec<_>, Vec<_>) = input::start(memory, vm.interrupter(), a.phone).into_iter().unzip();
    let keyboard = feeds[1].clone();
    devices.extend(hands);
    devices.extend(net::start(memory, vm.interrupter()));
    devices.push(sound::start(memory, vm.interrupter()));
    // (Compiled shaders are kept beside the phone's own disk.)
    if let Some(dir) = a.disks.iter().find(|d| d.0 == 5).and_then(|d| std::path::Path::new(&d.1).parent()) {
        crate::shaders::start(dir);
        crate::frame::LIGHT.store(true, Relaxed);
        let _ = crate::frame::MAP_FILE.set(dir.join("keymap.txt"));
    }
    let gold = goldfish::Devices::new(memory, vm.interrupter(), area.ptr as usize, started, feeds);
    let _ = crate::vk::AREA.set(crate::vk::Area { mapper: vm.mapper(), gpa: goldfish::AREA, host: area.ptr as usize, size: goldfish::AREA_SIZE });
    std::mem::forget(area);
    devices.push(vsock::start(memory, vm.interrupter(), gold.opener()));
    let bus = pci::Bus::new(devices, goldfish::Space::new(memory));
    let (off, hold) = (AtomicBool::new(false), Hold::default());
    let end = std::thread::scope(|s| {
        let all: Vec<_> = (0..a.cpus)
            .map(|i| {
                let (vm, dev, bus, gold, hold, off) = (vm.processor(i), &dev, &bus, &gold, &hold, &off);
                s.spawn(move || {
                    let r = processor(&vm, dev, bus, gold, hold, off);
                    off.store(true, Relaxed);
                    r
                })
            })
            .collect();
        while !off.load(Relaxed) && started.elapsed().as_secs() < a.seconds {
            if !gold.closed() {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            }
            if !keeps() || !gold.started() || crate::frame::QUIT.load(Relaxed) {
                break;
            }
            keep(&vm, a.cpus, &hold, &keyboard, || all.iter().for_each(|t| t.thread().unpark()), &off);
            if crate::frame::QUIT.load(Relaxed) {
                break;
            }
            gold.reopen();
        }
        if a.phone && !off.load(Relaxed) {
            // What Linux hasn't written to the disk yet would be lost.
            save(&keyboard);
        }
        if let Some(p) = &a.picture {
            println!("[hf] picture {}", if gold.picture(p) { "saved" } else { "not saved: nothing was shown" });
        }
        let late = !gold.closed() && !off.load(Relaxed);
        off.store(true, Relaxed);
        while !all.iter().all(|t| t.is_finished()) {
            (0..a.cpus).for_each(|i| vm.processor(i).canceler().cancel());
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let r = all.into_iter().map(|t| t.join().unwrap()).collect::<Result<Vec<()>, _>>();
        r.map(|_| late)
    });
    gold.stop();
    let n = |i: usize| EXITS[i].load(Relaxed);
    println!("[hf] {:.2} s; stops: {} port, {} device memory, {} other, {} recalled", started.elapsed().as_secs_f64(), n(2), n(1), n(0), n(3));
    // (WHvX64RegisterTsc: with more time than went by, its clock is wrong.)
    if let Ok(v) = vm.get(&[0x2000]) {
        println!("[hf] its counter: {:.2} s", v[0].0[0] as f64 / tsc as f64);
    }
    if let Some(what) = std::env::var("HF_FIND").ok().filter(|w| !w.is_empty()) {
        find(memory.bytes(0, size as usize).unwrap(), &what);
    }
    // The devices' threads may still use the memory and send interrupts:
    // both go with the program.
    std::mem::forget(ram);
    std::mem::forget(vm);
    if end? {
        println!("[hf] stopped after {} s", a.seconds);
    }
    if a.phone && crate::frame::AGAIN.load(Relaxed) {
        let dir = a.disks.iter().find(|d| d.0 == 5).and_then(|d| std::path::Path::new(&d.1).parent());
        other_mode(dir).map_err(|e| format!("it could not start again: {e}"))?;
    }
    Ok(())
}

/// Start this phone again as a desktop, or a desktop as a phone.
fn other_mode(dir: Option<&std::path::Path>) -> std::io::Result<()> {
    let desktop = !crate::input::desktop();
    // The screen it had in the other mode, else one like it.
    let (own, other) = if desktop { ("HF_SCREEN_PHONE", "HF_SCREEN_DESKTOP") } else { ("HF_SCREEN_DESKTOP", "HF_SCREEN_PHONE") };
    let now = std::env::var("HF_SCREEN").ok();
    let small = now.as_deref().is_some_and(|s| s.starts_with("720x") || s.starts_with("1440x810"));
    let screen = std::env::var(other).unwrap_or_else(|_| match (desktop, small) {
        (true, true) => "1440x810@120",
        (true, false) => "1920x1080@160",
        (false, true) => "720x1560@280",
        (false, false) => "1080x2340@420",
    }.into());
    let mut c = std::process::Command::new(std::env::current_exe()?);
    c.args(std::env::args_os().skip(1)).env("HF_MODE", if desktop { "desktop" } else { "phone" }).env("HF_SCREEN", screen).env("HF_AFTER", std::process::id().to_string());
    if let Some(s) = now {
        c.env(own, s);
    }
    #[cfg(windows)]
    let child = {
        use std::os::windows::process::CommandExt;
        // (Without a console of its own, if this has none.)
        if unsafe { GetConsoleWindow() }.is_null() {
            c.creation_flags(0x0800_0000);
        }
        c.spawn()?
    };
    // The manager knows its phones by this file.
    if let Some(f) = dir.and_then(|d| d.parent()).map(|d| d.join("running")) {
        let ours = format!("{} ", std::process::id());
        let known = std::fs::read_to_string(&f).is_ok_and(|t| t.starts_with(&ours));
        if let Some(made) = made(&child).filter(|_| known) {
            std::fs::write(f, format!("{} {made}", child.id()))?;
        }
    }
    Ok(())
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
    fn WaitForSingleObject(h: *mut std::ffi::c_void, ms: u32) -> u32;
    fn CloseHandle(h: *mut std::ffi::c_void) -> i32;
    fn GetConsoleWindow() -> *mut std::ffi::c_void;
    fn GetProcessTimes(p: *mut std::ffi::c_void, made: *mut u64, ended: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
}

/// Started by one that ends now ([`other_mode`]): its disks are free then.
fn after() {
    let Some(pid) = std::env::var("HF_AFTER").ok().and_then(|p| p.parse().ok()) else { return };
    // SAFETY: no other thread runs yet; the handle is ours to close.
    unsafe {
        std::env::remove_var("HF_AFTER");
        let h = OpenProcess(0x10_0000, 0, pid); // SYNCHRONIZE
        if !h.is_null() {
            WaitForSingleObject(h, 20_000);
            CloseHandle(h);
        }
    }
}

/// When a process was made.
fn made(p: &std::process::Child) -> Option<u64> {
    use std::os::windows::io::AsRawHandle;
    let mut t = [0u64; 4];
    let [a, b, c, d] = &mut t;
    // SAFETY: the handle is the child's, and open.
    (unsafe { GetProcessTimes(p.as_raw_handle().cast(), a, b, c, d) } != 0).then_some(t[0])
}
