//! Prototype: a real Linux kernel in the virtual machine (`hf linux`).
//!
//! Here HyperFluid is only the computer: processors, memory, a serial port
//! and an I/O APIC. The guest's kernel does the rest, so system calls, page
//! faults and switches between programs never leave the virtual machine.
//!
//! `hf linux <kernel> [--initrd <file>] [--init <program>] [--cpus n]
//! [--mb n] [--append <text>] [--seconds n] [--populate]`

use crate::whp::{reg, HostMem, Value, Vm, MAP_R, MAP_W, MAP_X};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;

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
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut a = Args { kernel: String::new(), initrd: None, init: None, append: String::new(), cpus: 1, mb: 1024, seconds: 30, populate: false };
    let mut it = args.iter();
    while let Some(k) = it.next() {
        let mut v = || it.next().cloned().ok_or(format!("{k} needs a value"));
        let num = |s: String| s.parse::<u64>().map_err(|e| format!("{s}: {e}"));
        match k.as_str() {
            "--initrd" => a.initrd = Some(v()?),
            "--init" => a.init = Some(v()?),
            "--append" => a.append = v()?,
            "--cpus" => a.cpus = num(v()?)?.clamp(1, 16) as u32,
            "--mb" => a.mb = num(v()?)?.clamp(256, 3000),
            "--seconds" => a.seconds = num(v()?)?,
            "--populate" => a.populate = true,
            _ => a.kernel = k.clone(),
        }
    }
    if a.kernel.is_empty() {
        return Err("which kernel? (hf linux <kernel> --init <program>)".into());
    }
    Ok(a)
}

/// An uncompressed initramfs with `program` as /init, and /dev.
fn initramfs(program: &[u8]) -> Vec<u8> {
    let mut o = Vec::new();
    let mut add = |name: &str, mode: u32, dev: (u32, u32), data: &[u8]| {
        o.extend(format!("070701{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}", 0, mode, 0, 0, 1, 0, data.len(), 0, 0, dev.0, dev.1, name.len() + 1, 0).bytes());
        o.extend(name.bytes());
        o.push(0);
        while o.len() % 4 != 0 {
            o.push(0);
        }
        o.extend(data);
        while o.len() % 4 != 0 {
            o.push(0);
        }
    };
    add("dev", 0o040755, (0, 0), &[]);
    add("dev/kmsg", 0o020600, (1, 11), &[]);
    add("dev/console", 0o020600, (5, 1), &[]);
    add("init", 0o100755, (0, 0), program);
    add("TRAILER!!!", 0, (0, 0), &[]);
    o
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
    let dsdt = put(acpi(b"DSDT", 2, &[]));
    let mut fadt = vec![0u8; 276 - 36];
    fadt[112 - 36..116 - 36].copy_from_slice(&(1u32 << 20 | 1 << 10 | 1).to_le_bytes()); // HW_REDUCED_ACPI
    fadt[109 - 36] = 1 << 2 | 1 << 5; // no VGA, no CMOS clock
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

/// What the processors share: the serial port and the I/O APIC.
struct Devices {
    ier: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    div: [u8; 2],
    line: Vec<u8>,
    select: u32,
    ioapic: [u32; 64],
    started: std::time::Instant,
}

impl Devices {
    fn read(&mut self, port: u16) -> u8 {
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
        match port.wrapping_sub(COM1) {
            0 if self.lcr & 0x80 != 0 => self.div[0] = v,
            1 if self.lcr & 0x80 != 0 => self.div[1] = v,
            0 if self.mcr & 0x10 != 0 => {}
            0 => {
                self.line.push(v);
                if v == b'\n' {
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

    fn mmio(&mut self, gpa: u64, write: Option<u32>) -> u32 {
        match (gpa.wrapping_sub(IOAPIC), write) {
            (0, Some(v)) => self.select = v & 0xff,
            (0, None) => return self.select,
            (0x10, Some(v)) if (0x10..0x40).contains(&self.select) => self.ioapic[self.select as usize] = v,
            (0x10, None) => {
                return match self.select {
                    1 => 23 << 16 | 0x11,
                    0x10..0x40 => self.ioapic[self.select as usize],
                    _ => 0,
                }
            }
            (_, None) => return u32::MAX,
            _ => {}
        }
        0
    }
}

/// `mov` between a 32-bit register and memory, as kernels use for device
/// registers: (register, its length), and None for the register if it
/// writes a constant.
fn decode(b: &[u8]) -> Option<(Option<u32>, u32, u32)> {
    let mut k = 0;
    let mut rex = 0;
    if b[k] & 0xf0 == 0x40 {
        rex = b[k];
        k += 1;
    }
    let op = b[k];
    if !matches!(op, 0x89 | 0x8b | 0xc7) {
        return None;
    }
    let m = b[k + 1];
    k += 2;
    let (md, rm) = (m >> 6, m & 7);
    if rm == 4 {
        if md == 0 && b[k] & 7 == 5 {
            k += 4;
        }
        k += 1;
    } else if md == 0 && rm == 5 {
        k += 4;
    }
    k += match md {
        1 => 1,
        2 => 4,
        _ => 0,
    };
    if op == 0xc7 {
        let v = u32::from_le_bytes(b.get(k..k + 4)?.try_into().ok()?);
        return Some((None, v, k as u32 + 4));
    }
    Some((Some(((rex as u32 & 4) << 1) | (m as u32 >> 3 & 7)), 0, k as u32))
}

/// One processor, until the computer is off.
fn processor(vm: &Vm, dev: &Mutex<Devices>, off: &AtomicBool) -> Result<(), String> {
    let mut c = Box::new([0u64; 32]);
    while !off.load(Relaxed) {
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
                    dev.lock().unwrap().write(port, rax as u8);
                    vm.set(&[(reg::RIP, Value::u64(rip + len))])?;
                } else {
                    let v = if (COM1..COM1 + 8).contains(&port) { dev.lock().unwrap().read(port) as u64 } else { u32::MAX as u64 };
                    let mask = if size == 4 { u32::MAX as u64 } else { (1 << (size * 8)) - 1 };
                    let rax = if size == 4 { v & mask } else { rax & !mask | v & mask };
                    vm.set(&[(reg::RIP, Value::u64(rip + len)), (reg::RAX, Value::u64(rax))])?;
                }
            }
            // Memory with nothing there: device registers.
            1 => {
                let gpa = u64_at(72);
                let n = (b[48] as usize).min(16);
                let Some((r, v, len)) = (n >= 7).then(|| decode(&b[52..52 + n])).flatten() else {
                    return Err(format!("access to {gpa:#x} at {rip:#x}: {:02x?}", &b[52..52 + n]));
                };
                let next = (reg::RIP, Value::u64(rip + len as u64));
                if u32_at(68) & 3 == 1 {
                    let v = match r {
                        Some(r) => vm.get(&[reg::RAX + r])?[0].0[0] as u32,
                        None => v,
                    };
                    dev.lock().unwrap().mmio(gpa, Some(v));
                    vm.set(&[next])?;
                } else {
                    let v = dev.lock().unwrap().mmio(gpa, None);
                    vm.set(&[next, (reg::RAX + r.unwrap_or(0), Value::u64(v as u64))])?;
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

pub fn main(args: &[String]) -> Result<(), String> {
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
    let line = format!("console=ttyS0 8250.nr_uarts=1 panic=-1 reboot=k {}\0", a.append);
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
    let dev = Mutex::new(Devices { ier: 0, lcr: 0, mcr: 0, scr: 0, div: [0; 2], line: Vec::new(), select: 0, ioapic: [0x1_0000; 64], started });
    let off = AtomicBool::new(false);
    let end = std::thread::scope(|s| {
        let all: Vec<_> = (0..a.cpus)
            .map(|i| {
                let (vm, dev, off) = (vm.processor(i), &dev, &off);
                s.spawn(move || {
                    let r = processor(&vm, dev, off);
                    off.store(true, Relaxed);
                    r
                })
            })
            .collect();
        while !off.load(Relaxed) && started.elapsed().as_secs() < a.seconds {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let late = !off.swap(true, Relaxed);
        while !all.iter().all(|t| t.is_finished()) {
            (0..a.cpus).for_each(|i| vm.processor(i).canceler().cancel());
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let r = all.into_iter().map(|t| t.join().unwrap()).collect::<Result<Vec<()>, _>>();
        r.map(|_| late)
    });
    let n = |i: usize| EXITS[i].load(Relaxed);
    println!("[hf] {:.2} s; stops: {} port, {} device memory, {} other, {} recalled", started.elapsed().as_secs_f64(), n(2), n(1), n(0), n(3));
    if end? {
        println!("[hf] stopped after {} s", a.seconds);
    }
    Ok(())
}
