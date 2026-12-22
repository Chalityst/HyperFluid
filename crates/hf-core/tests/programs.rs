use hf_core::asm::*;
use hf_core::linux::{Outcome, Process};
use hf_core::{boot_raw, Fault, Machine};

const BASE: u64 = 0x40_0000;

fn boot(prog: &[u32]) -> Machine {
    boot_raw(BASE, 1 << 20, &to_bytes(prog)).unwrap()
}

fn run(prog: &[u32]) -> (Outcome, Vec<u8>, Machine) {
    let m = boot(prog);
    let mut p = Process::from_machine(m, BASE + 4 * prog.len() as u64);
    let mut out = Vec::new();
    let r = p.run(&mut out, 10_000_000).expect("guest faulted");
    (r, out, p.m)
}

fn exit_code(prog: &[u32]) -> i32 {
    match run(prog).0 {
        Outcome::Exited(c) => c,
        other => panic!("guest did not exit: {other:?}"),
    }
}

#[test]
fn crc32_instructions_match_the_standard_check_values() {
    // CRC-32 and CRC-32C of "123456789" (init and final xor 0xffffffff).
    for (castagnoli, want) in [(false, 0xcbf4_3926u32), (true, 0xe306_9283)] {
        let mut p = vec![movz(2, 0xffff, 0), movk(2, 0xffff, 1)];
        for b in *b"123456789" {
            p.push(movz(1, b as u32, 0));
            p.push(crc32(castagnoli, 0, 2, 2, 1));
        }
        p.extend(exit_seq());
        let (_, _, m) = run(&p);
        assert_eq!(m.cpu.x[2] as u32 ^ 0xffff_ffff, want, "castagnoli={castagnoli}");
    }
    // The 64-bit form equals eight byte steps.
    let word = u64::from_le_bytes(*b"12345678");
    let mut p = vec![movz(2, 0x1234, 0), movz(3, 0x1234, 0)];
    for hw in 0..4 {
        p.push(if hw == 0 { movz(1, (word & 0xffff) as u32, 0) } else { movk(1, ((word >> (16 * hw)) & 0xffff) as u32, hw as u32) });
    }
    p.push(crc32(true, 3, 2, 2, 1)); // CRC32CX
    for k in 0..8 {
        p.push(movz(4, b"12345678"[k] as u32, 0));
        p.push(crc32(true, 0, 3, 3, 4)); // CRC32CB
    }
    p.extend(exit_seq());
    let (_, _, m) = run(&p);
    assert_eq!(m.cpu.x[2], m.cpu.x[3]);
}

#[test]
fn sum_1_to_100() {
    let mut p = vec![movz(0, 100, 0), movz(1, 0, 0)];
    p.push(add(true, 1, 1, 0)); // loop: x1 += x0
    p.push(subs_imm(true, 0, 0, 1));
    p.push(b_cond(cond::NE, -8));
    p.push(mov(0, 1));
    p.extend(exit_seq());
    assert_eq!(exit_code(&p), 5050);
}

#[test]
fn hello_world_write_syscall() {
    let msg = b"Hello from Hyperfluid!\n";
    let mut p = vec![
        movz(0, 1, 0),                 // fd = stdout
        adr(1, 7 * 4 - 4),             // x1 = &msg (instruction 1 -> word 7)
        movz(2, msg.len() as u32, 0),  // len
        movz(8, 64, 0),                // write
        svc(0),
        movz(0, 0, 0),
        b(8),                          // skip over the exit pair placement below
    ];
    // word 7: message bytes, padded to words
    let mut bytes = msg.to_vec();
    bytes.resize(bytes.len().div_ceil(4) * 4, 0);
    let msg_words: Vec<u32> = bytes.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
    let after = p.len() + msg_words.len();
    // fix the branch to jump past the message
    *p.last_mut().unwrap() = b(((after - (p.len() - 1)) * 4) as i64);
    p.extend(msg_words);
    p.extend(exit_seq());
    let (r, out, _) = run(&p);
    assert_eq!(r, Outcome::Exited(0));
    assert_eq!(out, msg);
}

#[test]
fn function_call_with_stack_frame() {
    // main: x0 = 6; bl square; exit(x0)
    // square: stp x29, x30, [sp, #-16]!; mul x0, x0, x0; ldp x29, x30, [sp], #16; ret
    let p = vec![
        movz(0, 6, 0),
        bl(12),
        movz(8, 93, 0),
        svc(0),
        stp_pre(29, 30, SP, -16),
        mul(true, 0, 0, 0),
        ldp_post(29, 30, SP, 16),
        ret(),
    ];
    let (r, _, m) = run(&p);
    assert_eq!(r, Outcome::Exited(36));
    assert_eq!(m.cpu.sp(), BASE + (1 << 20), "stack must be balanced");
}

#[test]
fn iterative_fibonacci() {
    // fib(20) = 6765
    let p = vec![
        movz(0, 20, 0), // n
        movz(1, 0, 0),  // a
        movz(2, 1, 0),  // b
        add(true, 3, 1, 2), // loop: t = a + b
        mov(1, 2),
        mov(2, 3),
        subs_imm(true, 0, 0, 1),
        b_cond(cond::NE, -16),
        mov(0, 1),
        movz(8, 93, 0),
        svc(0),
    ];
    assert_eq!(exit_code(&p), 6765);
}

#[test]
fn arithmetic_and_bitfield_ops() {
    let mut p = mov_imm(1, 0x1234_5678_9abc_def0);
    p.extend([
        0x92401C20,                // and  x0, x1, #0xff         -> 0xf0
        0xD37CEC23,                // lsl  x3, x1, #4
        0xD344FC24,                // lsr  x4, x1, #4
        movn(5, 0, 0),             // x5 = -1
        0x9344FCA6,                // asr  x6, x5, #4            -> -1
        0x93407CA7,                // sxtw x7, w5                -> -1
        movz(9, 100, 0),
        movz(10, 7, 0),
        udiv(true, 11, 9, 10),     // 14
        msub(true, 12, 11, 10, 9), // 100 - 14*7 = 2
        sdiv(true, 13, 5, 10),     // -1 / 7 = 0
        udiv(true, 14, 9, XZR),    // div by zero -> 0
        cmp(true, 9, 10),
        cset(true, 15, cond::GT),  // 1
        csel(true, 16, 10, 9, cond::LT), // 100
        brk(0),
    ]);
    let (r, _, m) = run(&p);
    assert!(matches!(r, Outcome::Stopped(_)));
    let x = &m.cpu.x;
    let v: u64 = 0x1234_5678_9abc_def0;
    assert_eq!(x[0], 0xf0);
    assert_eq!(x[3], v << 4);
    assert_eq!(x[4], v >> 4);
    assert_eq!(x[6], u64::MAX);
    assert_eq!(x[7], u64::MAX);
    assert_eq!(x[11], 14);
    assert_eq!(x[12], 2);
    assert_eq!(x[13], 0);
    assert_eq!(x[14], 0);
    assert_eq!(x[15], 1);
    assert_eq!(x[16], 100);
}

#[test]
fn byte_loads_and_stores() {
    let p = vec![
        sub_imm(true, SP, SP, 16),
        movz(1, 0xABCD, 0),
        str(1, SP, 0),
        ldrb(2, SP, 0), // 0xCD
        ldrb(3, SP, 1), // 0xAB
        add_imm(true, SP, SP, 16),
        add(true, 0, 2, 3),
        movz(8, 93, 0),
        svc(0),
    ];
    assert_eq!(exit_code(&p), 0xCD + 0xAB);
}

#[test]
fn w_register_writes_zero_upper_half() {
    let mut p = mov_imm(0, u64::MAX);
    p.push(add_imm(false, 0, 0, 1)); // w0 = 0xffffffff + 1 = 0, upper cleared
    p.push(brk(0));
    let (_, _, m) = run(&p);
    assert_eq!(m.cpu.x[0], 0);
}

#[test]
fn self_modifying_code_is_seen() {
    // Executes the patch site once (exit 1 path), then overwrites it with
    // "movz x0, #42" and jumps back: the decode cache must be invalidated.
    let patch = movz(0, 42, 0);
    let mut p = mov_imm(5, patch as u64);       // 2 words (movz + movk)
    p.extend([
        movz(6, 0, 0),                           // 2: first-pass flag
        movz(0, 1, 0),                           // 3: patch site
        cbnz(true, 6, 16),                       // 4: second pass -> exit
        movz(6, 1, 0),                           // 5
        adr(7, -12),                             // 6: x7 = &word3
        str_w(5, 7, 0),                          // 7: patch it
        // 8: jump back to the patch site
        b(-20),
        movz(8, 93, 0),                          // 9 (target of cbnz at 4: 4+4=8? see below)
        svc(0),
    ]);
    // cbnz at index 4 must land on index 9: offset 5 words.
    p[4] = cbnz(true, 6, 5 * 4);
    assert_eq!(exit_code(&p), 42);
}

#[test]
fn exclusive_and_lse_atomics() {
    // x1 = &slot (on stack); slot = 5
    let p = vec![
        sub_imm(true, SP, SP, 16),
        add_imm(true, 1, SP, 0),
        movz(2, 5, 0),
        str(2, 1, 0),
        0xC85F7C23, // ldxr  x3, [x1]          -> 5
        add_imm(true, 3, 3, 10),
        0xC8047C23, // stxr  w4, x3, [x1]      -> w4 = 0, slot = 15
        0xC8057C23, // stxr  w5, x3, [x1]      -> w5 = 1 (no reservation)
        movz(6, 15, 0),
        movz(7, 99, 0),
        0xC8A67C27, // cas   x6, x7, [x1]      -> match: slot = 99, x6 = 15
        movz(8, 1, 0),
        0xF8280029, // ldadd x8, x9, [x1]      -> x9 = 99, slot = 100
        0xF828802A, // swp   x8, x10, [x1]    -> x10 = 100, slot = 1
        ldr(11, 1, 0),
        brk(0),
    ];
    let (_, _, m) = run(&p);
    let x = &m.cpu.x;
    assert_eq!((x[3], x[4], x[5]), (15, 0, 1));
    assert_eq!(x[6], 15);
    assert_eq!(x[9], 99);
    assert_eq!(x[10], 100);
    assert_eq!(x[11], 1);
}

#[test]
fn tls_and_flags_system_registers() {
    let p = vec![
        movz(0, 0xBEEF, 0),
        0xD51BD040, // msr tpidr_el0, x0
        0xD53BD041, // mrs x1, tpidr_el0
        cmp(true, 0, 0), // Z=1, C=1
        0xD53B4202, // mrs x2, nzcv
        brk(0),
    ];
    let (_, _, m) = run(&p);
    assert_eq!(m.cpu.x[1], 0xBEEF);
    assert_eq!(m.cpu.x[2], 0x6000_0000);
}

#[test]
fn fp_scalar_basics() {
    let p = vec![
        0x1E7E1001, // fmov  d1, #-1.0
        0x1E61C020, // fsqrt d0, d1          -> default NaN
        0x9E660000, // fmov  x0, d0
        0x1E601002, // fmov  d2, #2.0
        0x1E61C043, // fsqrt d3, d2
        0x9E660061, // fmov  x1, d3
        0x1E622844, // fadd  d4, d2, d2      -> 4.0
        0x9E780082, // fcvtzs x2, d4         -> 4
        brk(0),
    ];
    let (_, _, m) = run(&p);
    assert_eq!(m.cpu.x[0], 0x7ff8_0000_0000_0000, "fsqrt(-1) = {:#x}", m.cpu.x[0]);
    assert_eq!(m.cpu.x[1], 2f64.sqrt().to_bits());
    assert_eq!(m.cpu.x[2], 4);
}

#[test]
fn undefined_instruction_faults_with_pc() {
    let mut m = boot(&[nop(), 0x0000_0000]);
    let err = m.run(10).unwrap_err();
    assert_eq!(err, Fault::Undefined { pc: BASE + 4, insn: 0 });
}

#[test]
fn unmapped_access_faults() {
    let mut p = mov_imm(1, 0xdead_0000);
    p.push(ldr(0, 1, 0));
    let mut m = boot(&p);
    assert!(matches!(m.run(10), Err(Fault::Unmapped { addr: 0xdead_0000, .. })));
}

#[test]
fn shll_widens_and_shifts() {
    // v1.2s = {5, 7}; SHLL v2.2d, v1.2s, #32; x2 = v2.d[0], x3 = v2.d[1].
    let p = [
        movz(0, 5, 0),
        movk(0, 7, 2),
        0x9e67_0001, // fmov d1, x0
        0x2ea1_3822, // shll v2.2d, v1.2s, #32
        0x4e08_3c42, // mov x2, v2.d[0]
        0x4e18_3c43, // mov x3, v2.d[1]
        movz(8, 93, 0),
        svc(0),
    ];
    let (_, _, m) = run(&p);
    assert_eq!((m.cpu.x[2], m.cpu.x[3]), (5 << 32, 7 << 32));
}

/// A blocked signal whose default action is terminate (32, which bionic's
/// timer thread waits for) stays pending until rt_sigtimedwait takes it,
/// whether it was sent to the process (kill) or to the thread (tgkill).
#[test]
fn blocked_default_terminate_signal_waits_for_sigtimedwait() {
    let mut p = vec![
        sub_imm(true, 31, 31, 16),
        movz(1, 0x8000, 1), // bit 31: signal 32
        str(1, 31, 0),
        // rt_sigprocmask(SIG_BLOCK, sp, NULL, 8)
        movz(0, 0, 0),
        add_imm(true, 1, 31, 0),
        movz(2, 0, 0),
        movz(3, 8, 0),
        movz(8, 135, 0),
        svc(0),
        // kill(getpid(), 32)
        movz(8, 172, 0),
        svc(0),
        mov(20, 0),
        movz(1, 32, 0),
        movz(8, 129, 0),
        svc(0),
    ];
    let wait = [
        // rt_sigtimedwait(sp, NULL, NULL, 8)
        add_imm(true, 0, 31, 0),
        movz(1, 0, 0),
        movz(2, 0, 0),
        movz(3, 8, 0),
        movz(8, 137, 0),
        svc(0),
    ];
    p.extend(wait);
    p.extend([
        mov(19, 0),
        // tgkill(pid, gettid(), 32)
        movz(8, 178, 0),
        svc(0),
        mov(1, 0),
        mov(0, 20),
        movz(2, 32, 0),
        movz(8, 131, 0),
        svc(0),
    ]);
    p.extend(wait);
    p.push(add(true, 0, 0, 19));
    p.extend(exit_seq());
    assert_eq!(exit_code(&p), 64);
}

/// A repeating POSIX timer on CLOCK_BOOTTIME_ALARM sends its signal to one
/// thread, as bionic's SIGEV_THREAD timers need: `rt_sigtimedwait` reports
/// SI_TIMER with the timer's value, and SI_TKILL for a `tgkill`.
#[test]
fn posix_timers_signal_a_thread() {
    const BUF: u64 = BASE + 0x8000; // mask, sigevent, timer id, itimerspec, siginfos
    let mut p = mov_imm(21, BUF);
    let put = |p: &mut Vec<u32>, at: u32, v: u64| {
        p.extend(mov_imm(9, v));
        p.push(str(9, 21, at));
    };
    let call = |p: &mut Vec<u32>, nr: u32| p.extend([movz(8, nr, 0), svc(0)]);
    put(&mut p, 0, 1 << 31); // signal 32
    p.extend([movz(0, 0, 0), mov(1, 21), movz(2, 0, 0), movz(3, 8, 0)]);
    call(&mut p, 135); // rt_sigprocmask(SIG_BLOCK)
    // sigevent {value 0x1234, signo 32, SIGEV_THREAD_ID, tid}
    put(&mut p, 16, 0x1234);
    put(&mut p, 24, 4 << 32 | 32);
    call(&mut p, 178); // gettid
    p.push(mov(20, 0));
    // No such thread: EINVAL (22 is added back below).
    p.extend([movz(9, 9999, 0), str(9, 21, 32), movz(0, 1, 0), add_imm(true, 1, 21, 16), add_imm(true, 2, 21, 96)]);
    call(&mut p, 107);
    p.push(mov(23, 0));
    p.push(str(20, 21, 32));
    p.extend([movz(0, 7, 0), add_imm(true, 1, 21, 16), add_imm(true, 2, 21, 96)]);
    call(&mut p, 107); // timer_create
    p.push(mov(22, 0)); // x22 collects results that must be 0
    p.extend([add(true, 22, 22, 23), add_imm(true, 22, 22, 22)]);
    for (at, v) in [(104, 0), (112, 1_000_000), (120, 0), (128, 1_000_000)] {
        put(&mut p, at, v);
    }
    p.extend([movz(0, 0, 0), movz(1, 0, 0), add_imm(true, 2, 21, 104), movz(3, 0, 0)]);
    call(&mut p, 110); // timer_settime(0, 0, {1 ms, 1 ms}, NULL)
    p.push(add(true, 22, 22, 0));
    let wait = |p: &mut Vec<u32>, info: u32| {
        p.extend([mov(0, 21), add_imm(true, 1, 21, info), movz(2, 0, 0), movz(3, 8, 0)]);
        call(p, 137); // rt_sigtimedwait
        p.extend([sub_imm(true, 0, 0, 32), add(true, 22, 22, 0)]);
    };
    wait(&mut p, 256);
    wait(&mut p, 384); // it repeats
    p.push(movz(0, 0, 0));
    call(&mut p, 111); // timer_delete
    p.push(add(true, 22, 22, 0));
    p.extend([mov(0, 20), mov(1, 20), movz(2, 32, 0)]);
    call(&mut p, 131); // tgkill(self): the main thread's tid is the pid
    wait(&mut p, 512);
    p.push(movz(0, 0, 0));
    call(&mut p, 111); // deleted already: EINVAL
    p.push(add(true, 0, 22, 0));
    p.extend(exit_seq());
    let (r, _, m) = run(&p);
    assert!(matches!(r, Outcome::Exited(c) if c as u8 == (-22i32) as u8), "{r:?}");
    let word = |at: u64| m.mem.read(BUF + at, 2).unwrap() as u32 as i32;
    for info in [256, 384] {
        assert_eq!((word(info), word(info + 8), word(info + 12), word(info + 24)), (32, -2, 0, 0x1234));
    }
    assert_eq!((word(512), word(512 + 8)), (32, -6));
}

/// Two timers with the same signal, one for a thread and one for the
/// process, keep their own siginfo (each of bionic's timer threads waits
/// for the same signal), and a deleted timer's pending signal goes too.
#[test]
fn posix_timers_sharing_a_signal_stay_apart() {
    const BUF: u64 = BASE + 0x8000;
    let mut p = mov_imm(21, BUF);
    let put = |p: &mut Vec<u32>, at: u32, v: u64| {
        p.extend(mov_imm(9, v));
        p.push(str(9, 21, at));
    };
    let call = |p: &mut Vec<u32>, nr: u32| p.extend([movz(8, nr, 0), svc(0)]);
    put(&mut p, 0, 1 << 31);
    p.extend([movz(0, 0, 0), mov(1, 21), movz(2, 0, 0), movz(3, 8, 0)]);
    call(&mut p, 135);
    call(&mut p, 178);
    p.push(str(0, 21, 32));
    put(&mut p, 104, 0);
    put(&mut p, 112, 0);
    put(&mut p, 120, 0);
    put(&mut p, 128, 1_000_000); // once, after 1 ms
    // Timer 0 is for this thread, timer 1 for the process.
    for (id, value, notify) in [(0u32, 0x1111u64, 4u64), (1, 0x2222, 0)] {
        put(&mut p, 16, value);
        put(&mut p, 24, notify << 32 | 32);
        p.extend([movz(0, 1, 0), add_imm(true, 1, 21, 16), add_imm(true, 2, 21, 96)]);
        call(&mut p, 107);
        p.extend([movz(0, id, 0), movz(1, 0, 0), add_imm(true, 2, 21, 104), movz(3, 0, 0)]);
        call(&mut p, 110);
    }
    // nanosleep(5 ms): both fire meanwhile.
    put(&mut p, 128, 5_000_000);
    let sleep = [add_imm(true, 0, 21, 120), movz(1, 0, 0), movz(8, 101, 0), svc(0)];
    p.extend(sleep);
    let wait = |p: &mut Vec<u32>, info: u32| {
        p.extend([mov(0, 21), add_imm(true, 1, 21, info), add_imm(true, 2, 21, 104), movz(3, 8, 0)]);
        call(p, 137); // (a zero timeout: take what is pending)
    };
    wait(&mut p, 256);
    wait(&mut p, 384);
    // Timer 0 again; deleted once it has fired: nothing is left pending.
    p.extend([movz(0, 0, 0), movz(1, 0, 0), add_imm(true, 2, 21, 104), movz(3, 0, 0)]);
    call(&mut p, 110);
    p.extend(sleep);
    p.extend(sleep);
    p.push(movz(0, 0, 0));
    call(&mut p, 111);
    wait(&mut p, 512);
    p.extend(exit_seq());
    let (r, _, m) = run(&p);
    assert!(matches!(r, Outcome::Exited(c) if c as u8 == (-11i32) as u8), "EAGAIN at the end: {r:?}");
    let word = |at: u64| m.mem.read(BUF + at, 2).unwrap() as u32 as i32;
    let got: Vec<_> = [256, 384].iter().map(|&i| (word(i), word(i + 8), word(i + 12), word(i + 24))).collect();
    assert_eq!(got, [(32, -2, 0, 0x1111), (32, -2, 1, 0x2222)]);
}
