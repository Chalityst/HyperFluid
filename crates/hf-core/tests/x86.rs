//! x86-64 programs on the hypervisor (Windows only), hand-assembled.

#![cfg(windows)]

use hf_core::linux::{Outcome, Process};
use hf_core::machine::Arch;
use hf_core::boot_raw;

const BASE: u64 = 0x40_0000;
const FLAG: u64 = BASE + 0x8000;

/// One virtual machine at a time.
static VM: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Run `f` on a thread of its own, whose virtual machine is gone when it ends.
fn alone(f: fn()) {
    let _vm = VM.lock().unwrap_or_else(|e| e.into_inner());
    if std::env::var_os("HF_CPUS").is_none() {
        // SAFETY: the other tests wait, and nothing else reads variables.
        unsafe { std::env::set_var("HF_CPUS", "4") };
    }
    if let Err(e) = std::thread::spawn(f).join() {
        std::panic::resume_unwind(e);
    }
}

/// A few x86-64 instructions, with forward jumps patched by label.
#[derive(Default)]
struct Code {
    b: Vec<u8>,
    labels: Vec<(String, usize)>,
    fixups: Vec<(usize, String)>,
}

impl Code {
    fn raw(&mut self, b: &[u8]) -> &mut Self {
        self.b.extend_from_slice(b);
        self
    }
    fn label(&mut self, l: &str) -> &mut Self {
        self.labels.push((l.into(), self.b.len()));
        self
    }
    /// A rel32 jump (`op` is its opcode bytes) to `l`.
    fn jump(&mut self, op: &[u8], l: &str) -> &mut Self {
        self.raw(op);
        self.fixups.push((self.b.len(), l.into()));
        self.raw(&[0; 4])
    }
    fn mov_imm(&mut self, reg: u8, v: u64) -> &mut Self {
        self.raw(&[0x48 | (reg >> 3), 0xb8 + (reg & 7)]).raw(&v.to_le_bytes())
    }
    fn syscall(&mut self, nr: u32) -> &mut Self {
        self.raw(&[0xb8]).raw(&nr.to_le_bytes()).raw(&[0x0f, 0x05])
    }
    fn bytes(mut self) -> Vec<u8> {
        for (at, l) in &self.fixups {
            let to = self.labels.iter().find(|x| &x.0 == l).unwrap().1;
            let rel = (to as i64 - (*at as i64 + 4)) as i32;
            self.b[*at..*at + 4].copy_from_slice(&rel.to_le_bytes());
        }
        self.b
    }
}

/// Two threads fill xmm0..15 (both halves) and MXCSR with values of their
/// own, then yield to each other and check them after every switch.
#[test]
fn threads_keep_their_vector_registers_across_switches() {
    alone(switch_vector_registers);
}

fn switch_vector_registers() {
    let mut c = Code::default();
    const RAX: u8 = 0;
    const RBX: u8 = 3;
    const RBP: u8 = 5;
    // clone(CLONE_VM|FS|FILES|SIGHAND|THREAD|SYSVSEM, stack)
    c.raw(&[0x48, 0xc7, 0xc7]).raw(&0x50f00u32.to_le_bytes()); // mov rdi, flags
    c.mov_imm(6, BASE + 0xf0000); // rsi: the child's stack
    c.raw(&[0x31, 0xd2, 0x4d, 0x31, 0xd2, 0x4d, 0x31, 0xc0]); // xor edx; xor r10; xor r8
    c.syscall(56);
    c.raw(&[0x48, 0x85, 0xc0]).jump(&[0x0f, 0x84], "child"); // test rax, rax; jz
    c.mov_imm(RBP, 0x1111_0000_0000_0000).raw(&[0x4d, 0x31, 0xed]).jump(&[0xe9], "common"); // r13 = 0
    c.label("child").mov_imm(RBP, 0x2222_0000_0000_0000).raw(&[0x41, 0xbd, 1, 0, 0, 0]); // r13d = 1
    c.label("common");
    // MXCSR: round down (parent) or up (child), from rbp's top bits.
    c.raw(&[0x48, 0x89, 0xe8, 0x48, 0xc1, 0xe8, 0x3c]); // mov rax, rbp; shr rax, 60 (1 or 2)
    c.raw(&[0x48, 0xc1, 0xe0, 0x0d, 0x48, 0x0d]).raw(&0x1f80u32.to_le_bytes()); // shl rax, 13; or rax, 0x1f80
    c.raw(&[0x50, 0x0f, 0xae, 0x14, 0x24, 0x58]); // push rax; ldmxcsr [rsp]; pop rax
    for n in 0..16u8 {
        let rex = 0x48 | if n >= 8 { 4 } else { 0 };
        // rax = rbp + n; xmmN.low = rax; rax = !rax; xmm15 high half via pinsrq.
        c.raw(&[0x48, 0x89, 0xe8, 0x48, 0x83, 0xc0, n]);
        c.raw(&[0x66, rex, 0x0f, 0x6e, 0xc0 | (n & 7) << 3]); // movq xmmN, rax
        c.raw(&[0x48, 0xf7, 0xd0]); // not rax
        c.raw(&[0x66, rex, 0x0f, 0x3a, 0x22, 0xc0 | (n & 7) << 3, 1]); // pinsrq xmmN, rax, 1
    }
    c.raw(&[0x41, 0xbc]).raw(&2000u32.to_le_bytes()); // r12d = 2000
    c.label("loop").syscall(24); // sched_yield
    for n in 0..16u8 {
        let rex = 0x48 | if n >= 8 { 4 } else { 0 };
        c.raw(&[0x48, 0x89, 0xeb, 0x48, 0x83, 0xc3, n]); // rbx = rbp + n
        c.raw(&[0x66, rex, 0x0f, 0x7e, 0xc0 | (n & 7) << 3]); // movq rax, xmmN
        c.raw(&[0x48, 0x39, 0xd8]).jump(&[0x0f, 0x85], "fail"); // cmp rax, rbx; jne
        c.raw(&[0x48, 0xf7, 0xd3]); // not rbx
        c.raw(&[0x66, rex, 0x0f, 0x3a, 0x16, 0xc0 | (n & 7) << 3, 1]); // pextrq rax, xmmN, 1
        c.raw(&[0x48, 0x39, 0xd8]).jump(&[0x0f, 0x85], "fail");
    }
    c.raw(&[0x50, 0x0f, 0xae, 0x1c, 0x24, 0x58]); // push rax; stmxcsr [rsp]; pop rax
    c.raw(&[0x48, 0x89, 0xeb, 0x48, 0xc1, 0xeb, 0x3c, 0x48, 0xc1, 0xe3, 0x0d, 0x48, 0x81, 0xcb]).raw(&0x1f80u32.to_le_bytes());
    c.raw(&[0x48, 0x25]).raw(&0xffffu32.to_le_bytes()); // and rax, 0xffff (drop the sticky flags' top)
    c.raw(&[0x48, 0x83, 0xe0, 0xc0u8]); // and rax, ~0x3f (the exception flags)
    c.raw(&[0x48, 0x39, 0xd8]).jump(&[0x0f, 0x85], "fail");
    c.raw(&[0x41, 0xff, 0xcc]).jump(&[0x0f, 0x85], "loop"); // dec r12d; jnz
    c.raw(&[0x4d, 0x85, 0xed]).jump(&[0x0f, 0x85], "done"); // test r13, r13; jnz
    // The parent waits for the child's flag, then exits 0.
    c.label("wait").syscall(24);
    c.raw(&[0x48, 0x8b, 0x04, 0x25]).raw(&(FLAG as u32).to_le_bytes()); // mov rax, [FLAG]
    c.raw(&[0x48, 0x85, 0xc0]).jump(&[0x0f, 0x84], "wait");
    c.raw(&[0x31, 0xff]).syscall(231); // exit_group(0)
    c.label("done").raw(&[0x48, 0xc7, 0x04, 0x25]).raw(&(FLAG as u32).to_le_bytes()).raw(&1u32.to_le_bytes());
    c.raw(&[0x31, 0xff]).syscall(60); // exit(0)
    c.label("fail").raw(&[0xbf, 1, 0, 0, 0]).syscall(231); // exit_group(1)
    let _ = (RAX, RBX);
    let code = c.bytes();
    let mut m = boot_raw(BASE, 1 << 20, &code).unwrap();
    m.cpu.arch = Arch::X64;
    m.cpu.set_sp((BASE + 0xe0000) & !0xf);
    let mut p = Process::from_machine(m, BASE + code.len() as u64);
    let r = p.run(&mut Vec::new(), 1_000_000_000).expect("guest faulted");
    assert!(matches!(r, Outcome::Exited(0)), "{r:?}");
}

/// Fill memory, then fork over and over; parent and child each rewrite all
/// of it and check that they see only their own writes. (A page table entry
/// changed without the TLB flush it needs shows up as a wrong value here.)
#[test]
fn forks_see_only_their_own_writes() {
    alone(fork_and_rewrite);
}

fn fork_and_rewrite() {
    const PAGES: u32 = 200;
    let data = BASE + 0x1_0000;
    let mut c = Code::default();
    // rbx: the value all pages hold; r12d: rounds left.
    c.mov_imm(3, 1).raw(&[0x41, 0xbc]).raw(&50u32.to_le_bytes());
    // [every page] = rbx
    let fill = |c: &mut Code, l: &str| {
        c.mov_imm(7, data).raw(&[0xb9]).raw(&PAGES.to_le_bytes()); // rdi, ecx
        c.label(l).raw(&[0x48, 0x89, 0x1f]); // mov [rdi], rbx
        c.raw(&[0x48, 0x81, 0xc7]).raw(&4096u32.to_le_bytes()); // add rdi, 4096
        c.raw(&[0xff, 0xc9]).jump(&[0x0f, 0x85], l); // dec ecx; jnz
    };
    let check = |c: &mut Code, l: &str| {
        c.mov_imm(7, data).raw(&[0xb9]).raw(&PAGES.to_le_bytes());
        c.label(l).raw(&[0x48, 0x39, 0x1f]).jump(&[0x0f, 0x85], "fail"); // cmp [rdi], rbx; jne
        c.raw(&[0x48, 0x81, 0xc7]).raw(&4096u32.to_le_bytes());
        c.raw(&[0xff, 0xc9]).jump(&[0x0f, 0x85], l);
    };
    fill(&mut c, "first");
    c.label("round").syscall(57); // fork
    c.raw(&[0x48, 0x85, 0xc0]).jump(&[0x0f, 0x84], "child");
    check(&mut c, "p1");
    c.raw(&[0x48, 0xff, 0xc3]); // inc rbx
    fill(&mut c, "p2");
    c.syscall(24); // sched_yield: let the child run
    check(&mut c, "p3");
    // wait4(-1, FLAG, 0, 0), and its status must be 0.
    c.raw(&[0x48, 0xc7, 0xc7, 0xff, 0xff, 0xff, 0xff]).mov_imm(6, FLAG).raw(&[0x31, 0xd2, 0x4d, 0x31, 0xd2]).syscall(61);
    c.raw(&[0x8b, 0x04, 0x25]).raw(&(FLAG as u32).to_le_bytes()); // mov eax, [FLAG]
    c.raw(&[0x85, 0xc0]).jump(&[0x0f, 0x85], "fail");
    check(&mut c, "p4");
    c.raw(&[0x41, 0xff, 0xcc]).jump(&[0x0f, 0x85], "round"); // dec r12d; jnz
    c.raw(&[0x31, 0xff]).syscall(231);
    c.label("child");
    check(&mut c, "c1");
    c.raw(&[0x48, 0x81, 0xc3]).raw(&1000u32.to_le_bytes()); // add rbx, 1000
    fill(&mut c, "c2");
    c.syscall(24);
    check(&mut c, "c3");
    c.raw(&[0x31, 0xff]).syscall(231);
    c.label("fail").raw(&[0xbf, 1, 0, 0, 0]).syscall(231);
    let code = c.bytes();
    let mut m = boot_raw(BASE, 1 << 20, &code).unwrap();
    m.cpu.arch = Arch::X64;
    m.cpu.set_sp((BASE + 0xff000) & !0xf);
    let mut p = Process::from_machine(m, BASE + code.len() as u64);
    let r = p.run(&mut Vec::new(), 10_000_000_000).expect("guest faulted");
    assert!(matches!(r, Outcome::Exited(0)), "{r:?}");
    eprint!("{}", hf_core::hv::stats::report());
}

/// One thread forks again and again, so that its next write to a page moves
/// the page to another frame; a second one reads that page all the while.
/// Once the first says (in shared memory) that it wrote, the second must see
/// it: its processor may not go on with the old frame.
#[test]
fn threads_see_pages_that_moved() {
    alone(move_pages);
}

fn move_pages() {
    let page = BASE + 0x2_0000;
    let mut c = Code::default();
    // r14 = mmap(there, 4096, RW, SHARED|ANONYMOUS|FIXED, -1, 0)
    c.mov_imm(7, page + 0x1_0000).mov_imm(6, 4096).mov_imm(2, 3).mov_imm(10, 0x31).mov_imm(8, u64::MAX).raw(&[0x4d, 0x31, 0xc9]).syscall(9);
    c.raw(&[0x49, 0x89, 0xc6]); // mov r14, rax
    c.mov_imm(5, page); // rbp
    c.raw(&[0x48, 0xc7, 0xc7]).raw(&0x50f00u32.to_le_bytes()); // mov rdi, flags
    c.mov_imm(6, BASE + 0xf0000).raw(&[0x31, 0xd2, 0x4d, 0x31, 0xd2, 0x4d, 0x31, 0xc0]).syscall(56);
    c.raw(&[0x48, 0x85, 0xc0]).jump(&[0x0f, 0x84], "reader");
    c.mov_imm(12, 1);
    c.label("round").syscall(57);
    c.raw(&[0x48, 0x85, 0xc0]).jump(&[0x0f, 0x84], "gone");
    c.raw(&[0x4c, 0x89, 0x65, 0x00]); // mov [rbp], r12
    c.raw(&[0x4d, 0x89, 0x26]); // mov [r14], r12
    c.mov_imm(7, u64::MAX).raw(&[0x31, 0xf6, 0x31, 0xd2, 0x4d, 0x31, 0xd2]).syscall(61); // wait4
    c.raw(&[0x49, 0xff, 0xc4]); // inc r12
    c.raw(&[0x49, 0x81, 0xfc]).raw(&2000u32.to_le_bytes()).jump(&[0x0f, 0x85], "round"); // cmp r12, 2000
    c.raw(&[0x31, 0xff]).syscall(231);
    c.label("gone").raw(&[0x31, 0xff]).syscall(231);
    c.label("reader");
    c.raw(&[0x49, 0x8b, 0x06]); // mov rax, [r14]
    c.raw(&[0x48, 0x8b, 0x5d, 0x00]); // mov rbx, [rbp]
    c.raw(&[0x48, 0x39, 0xc3]).jump(&[0x0f, 0x82], "fail"); // cmp rbx, rax; jb
    c.raw(&[0xe9]).raw(&(-(3 + 4 + 3 + 6 + 5i32)).to_le_bytes()); // jmp reader
    c.label("fail").raw(&[0xbf, 1, 0, 0, 0]).syscall(231);
    let code = c.bytes();
    let mut m = boot_raw(BASE, 1 << 20, &code).unwrap();
    m.cpu.arch = Arch::X64;
    m.cpu.set_sp((BASE + 0xe0000) & !0xf);
    let mut p = Process::from_machine(m, BASE + code.len() as u64);
    let r = p.run(&mut Vec::new(), 100_000_000_000).expect("guest faulted");
    eprint!("{}", hf_core::hv::stats::report());
    assert!(matches!(r, Outcome::Exited(0)), "{r:?}");
}
