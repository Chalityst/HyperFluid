//! `ptrace`, as far as Android's crash reporter goes: attach to the threads
//! of another process, stop them, read their registers, follow a `clone`,
//! and let them go. A tracee doesn't stop for signals or system calls, and
//! nothing can be written to it.

use super::*;

const PEEKTEXT: u64 = 1;
const PEEKDATA: u64 = 2;
const PEEKUSER: u64 = 3;
const CONT: u64 = 7;
const GETREGS: u64 = 12;
const ATTACH: u64 = 16;
const DETACH: u64 = 17;
const SETOPTIONS: u64 = 0x4200;
const GETEVENTMSG: u64 = 0x4201;
const GETREGSET: u64 = 0x4204;
const SEIZE: u64 = 0x4206;
const INTERRUPT: u64 = 0x4207;

const EVENT_FORK: u32 = 1;
const EVENT_VFORK: u32 = 2;
const EVENT_CLONE: u32 = 3;
const EVENT_STOP: u32 = 128;
const O_EXITKILL: u64 = 0x10_0000;
/// The options there are; most have no effect.
const OPTIONS: u64 = 0xff | O_EXITKILL | 0x20_0000;

const NT_PRSTATUS: u64 = 1;
const SIGTRAP: u32 = 5;
const SIGSTOP: u32 = 19;
const EIO: i64 = 5;

/// One traced thread.
pub(super) struct Trace {
    tracer: u64,
    options: u64,
    /// Why it stopped, as `wait4` reports it, until someone asks.
    news: Option<u32>,
    /// `PTRACE_GETEVENTMSG`: the thread a clone made.
    message: u64,
}

/// What `wait4` reports for a stop with an event.
fn event(e: u32) -> u32 {
    e << 16 | SIGTRAP << 8 | 0x7f
}

impl Process {
    pub(super) fn ptrace(&mut self, a: [u64; 6]) -> Result<i64, i64> {
        let [req, tid, addr, data, ..] = a;
        let tid = tid as i32 as u64;
        if matches!(req, SEIZE | ATTACH) {
            let (k, t) = self.other_thread(tid).ok_or(if self.threads.iter().any(|t| t.tid == tid) { EPERM } else { ESRCH })?;
            self.may_inspect(self.procs[k].pid)?;
            if self.traces.get(&tid).is_some_and(|t| t.tracer != self.pid || self.other_thread(tid).is_some()) {
                return Err(EPERM);
            }
            if req == SEIZE && (addr != 0 || data & !OPTIONS != 0) {
                return Err(EIO);
            }
            let (options, news) = if req == SEIZE { (data, None) } else { (0, Some(SIGSTOP << 8 | 0x7f)) };
            self.traces.insert(tid, Trace { tracer: self.pid, options, news, message: 0 });
            if req == ATTACH {
                self.stop_thread(k, t);
            }
            return Ok(0);
        }
        // Everything else is for one's own tracees.
        let me = self.pid;
        let (k, t) = self.other_thread(tid).filter(|_| self.traces.get(&tid).is_some_and(|t| t.tracer == me)).ok_or(ESRCH)?;
        let stopped = matches!(self.procs[k].threads[t].state, TState::Stopped { .. });
        let trace = self.traces.get_mut(&tid).unwrap();
        if req == INTERRUPT {
            if !stopped {
                trace.news = Some(event(EVENT_STOP));
                self.stop_thread(k, t);
            }
            return Ok(0);
        }
        if !stopped {
            return Err(ESRCH);
        }
        match req {
            CONT | DETACH => {
                if data > 64 {
                    return Err(EIO);
                }
                trace.news = None;
                if req == DETACH {
                    self.traces.remove(&tid);
                }
                self.resume_thread(k, t);
                if data != 0 {
                    // The signal it goes on with. (It may end the process.)
                    let pid = self.procs[k].pid;
                    self.signal(pid, Some(tid), data as usize);
                }
                Ok(0)
            }
            SETOPTIONS if data & !OPTIONS != 0 => Err(EINVAL),
            SETOPTIONS => {
                trace.options = data;
                Ok(0)
            }
            GETEVENTMSG => {
                let m = trace.message;
                self.write_bytes(data, &m.to_le_bytes()).map(|_| 0)
            }
            PEEKTEXT | PEEKDATA => {
                let b = self.procs[k].m.mem.read_bytes(addr, 8).map_err(|_| EIO)?;
                self.write_bytes(data, &b).map(|_| 0)
            }
            PEEKUSER => {
                let regs = self.user_regs(k, t);
                let b = if addr % 8 == 0 { regs.get(addr as usize..).and_then(|r| r.get(..8)) } else { None };
                // (Past the registers: the debug registers, all clear.)
                self.write_bytes(data, b.unwrap_or(&[0; 8])).map(|_| 0)
            }
            GETREGS if self.x64() => {
                let regs = self.user_regs(k, t);
                self.write_bytes(data, &regs).map(|_| 0)
            }
            GETREGSET if addr == NT_PRSTATUS => {
                let iov = self.read_bytes(data, 16)?;
                let word = |i: usize| u64::from_le_bytes(iov[i..i + 8].try_into().unwrap());
                let regs = self.user_regs(k, t);
                let n = regs.len().min(word(8) as usize);
                self.write_bytes(word(0), &regs[..n])?;
                self.write_bytes(data + 8, &(n as u64).to_le_bytes()).map(|_| 0)
            }
            GETREGSET => Err(EINVAL),
            _ => Err(EIO),
        }
    }

    /// Whether the running process may look into another: root may, and
    /// a process of the same user (all its ids, as on Linux).
    pub(super) fn may_inspect(&self, pid: u64) -> Result<(), i64> {
        let Some(p) = self.procs.iter().find(|p| p.pid == pid) else { return Ok(()) };
        let me = &self.cred;
        let same = p.cred.uid == [me.uid[1]; 3] && p.cred.gid == [me.gid[1]; 3];
        if me.uid[1] == 0 || same { Ok(()) } else { Err(EPERM) }
    }

    /// A live thread of a process that isn't the running one.
    fn other_thread(&self, tid: u64) -> Option<(usize, usize)> {
        self.procs.iter().enumerate().filter(|(_, p)| p.ended.is_none()).find_map(|(k, p)| {
            p.threads.iter().position(|t| t.tid == tid && !matches!(t.state, TState::Dead)).map(|t| (k, t))
        })
    }

    /// (Its wait, if it has one, is given up: the call starts over later.)
    fn stop_thread(&mut self, k: usize, t: usize) {
        self.land(self.procs[k].pid);
        let th = &mut self.procs[k].threads[t];
        let rerun = matches!(th.state, TState::Blocked(_) | TState::Futex { .. });
        th.state = TState::Stopped { rerun };
    }

    fn resume_thread(&mut self, k: usize, t: usize) {
        let p = &mut self.procs[k];
        let TState::Stopped { rerun } = p.threads[t].state else { return };
        p.threads[t].state = TState::Runnable;
        self.smp.woke = true;
        let cpu = if t == p.cur { &mut p.m.cpu } else { &mut p.threads[t].cpu };
        if rerun {
            cpu.pc -= cpu.syscall_len();
        }
        self.waits.runnable.insert(p.pid);
    }

    /// `struct user_regs_struct` (x86-64) or `user_pt_regs` (arm64).
    fn user_regs(&self, k: usize, t: usize) -> Vec<u8> {
        let p = &self.procs[k];
        let c = if t == p.cur { &p.m.cpu } else { &p.threads[t].cpu };
        let regs: Vec<u64> = if c.arch == Arch::X64 {
            let mut r: Vec<u64> = [15, 14, 13, 12, 5, 3, 11, 10, 9, 8, 0, 1, 2, 6, 7].iter().map(|&i| c.x[i]).collect();
            // orig_rax, rip, cs, eflags, rsp, ss, fs_base, gs_base, ds..gs.
            r.extend([u64::MAX, c.pc, 0x33, c.x[16] | 0x202, c.sp(), 0x2b, c.tpidr_el0, c.x[17], 0, 0, 0, 0]);
            r
        } else {
            c.x[..31].iter().copied().chain([c.sp(), c.pc, crate::signal::pstate(c)]).collect()
        };
        regs.iter().flat_map(|r| r.to_le_bytes()).collect()
    }

    /// The running thread made thread `child` with `clone(flags)`: if it is
    /// traced for that, both stop.
    pub(super) fn traced_clone(&mut self, flags: u64, r: Flow) -> Flow {
        let Flow::Ret(child) = r else { return r };
        let tid = self.tid();
        let e = match flags {
            f if f & clone_flags::CLONE_VFORK != 0 => EVENT_VFORK,
            f if f & 0xff == SIGCHLD as u64 => EVENT_FORK,
            _ => EVENT_CLONE,
        };
        let Some(trace) = self.traces.get_mut(&tid).filter(|t| child > 0 && t.options & 1 << e != 0) else { return r };
        trace.news = Some(event(e));
        trace.message = child as u64;
        let new = Trace { tracer: trace.tracer, options: trace.options, news: Some(event(EVENT_STOP)), message: 0 };
        self.traces.insert(child as u64, new);
        if let Some((k, t)) = self.other_thread(child as u64) {
            self.stop_thread(k, t);
        } else if let Some(th) = self.threads.iter_mut().find(|t| t.tid == child as u64) {
            th.state = TState::Stopped { rerun: false };
        }
        self.m.cpu.x[0] = child as u64;
        self.threads[self.cur].state = TState::Stopped { rerun: false };
        Flow::Switch
    }

    /// The tracees of `tracer` that `wait4(want)` is about, and whether each
    /// has a stop to report.
    pub(super) fn tracees(&self, tracer: u64, want: i64) -> impl Iterator<Item = (u64, bool)> + '_ {
        self.traces.iter().filter(move |(tid, t)| t.tracer == tracer && (want < 0 || **tid == want as u64)).map(|(tid, t)| (*tid, t.news.is_some()))
    }

    /// The status of a stop, which is reported once.
    pub(super) fn take_stop(&mut self, tid: u64) -> u32 {
        self.traces.get_mut(&tid).and_then(|t| t.news.take()).unwrap_or(0)
    }

    pub(super) fn traced_lives(&self, tid: u64) -> bool {
        // (The tracee may be the one running.)
        self.other_thread(tid).is_some() || self.threads.iter().any(|t| t.tid == tid && !matches!(t.state, TState::Dead))
    }

    pub(super) fn tracer_of(&self, tid: u64) -> u64 {
        self.traces.get(&tid).map_or(0, |t| t.tracer)
    }

    /// The running process ended: nobody traces its threads, and what it
    /// traced goes on (or ends too, if it asked for that).
    pub(super) fn trace_ended(&mut self) {
        for t in &self.threads {
            self.traces.remove(&t.tid);
        }
        let me = self.pid;
        let mine: Vec<u64> = self.tracees(me, -1).map(|t| t.0).collect();
        for tid in mine {
            let options = self.traces.remove(&tid).unwrap().options;
            let Some((k, t)) = self.other_thread(tid) else { continue };
            self.resume_thread(k, t);
            if options & O_EXITKILL != 0 {
                let (pid, first) = (self.procs[k].pid, self.procs[k].pid == PID);
                if !first {
                    self.kill_pid(pid, SIGKILL as i32);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUF: u64 = 0x40_8000;
    const WALL: u64 = 0x4000_0000;

    fn call(p: &mut Process, n: u64, a: &[u64]) -> i64 {
        let mut args = [0; 6];
        args[..a.len()].copy_from_slice(a);
        match p.dispatch(n, args, &mut Vec::new()) {
            Flow::Ret(v) => v,
            Flow::Switch => i64::MIN,
            _ => panic!("syscall {n}"),
        }
    }

    /// A process, its child (with the parent's memory), and which is which
    /// in `procs`: 0 is the child.
    fn pair() -> (Process, u64) {
        let mut p = Process::from_machine(crate::boot_raw(0x40_0000, 1 << 20, &[0; 16]).unwrap(), 0x40_0010);
        let child = call(&mut p, nr::CLONE, &[17]) as u64;
        (p, child)
    }

    fn status(p: &Process) -> u32 {
        p.read_u32(BUF).unwrap()
    }

    /// The steps of crash_dump64.
    #[test]
    fn a_thread_is_stopped_read_and_followed() {
        let (mut p, child) = pair();
        assert_eq!(call(&mut p, nr::PTRACE, &[GETEVENTMSG, child, 0, BUF]), -ESRCH, "not traced");
        let me = p.pid;
        assert_eq!(call(&mut p, nr::PTRACE, &[SEIZE, me, 0, 0]), -EPERM, "itself");
        assert_eq!(call(&mut p, nr::PTRACE, &[SEIZE, child, 0, 8]), 0);
        assert_eq!(call(&mut p, nr::PTRACE, &[SEIZE, child, 0, 8]), -EPERM, "twice");
        assert_eq!(call(&mut p, nr::WAIT4, &[child, BUF, WALL | 1]), 0, "still running");
        p.procs[0].m.cpu.pc = 0x1234;
        assert_eq!(call(&mut p, nr::PTRACE, &[INTERRUPT, child, 0, 0]), 0);
        assert!(!p.procs[0].threads[0].state.runnable());
        assert_eq!(call(&mut p, nr::WAIT4, &[child, BUF, WALL]), child as i64);
        assert_eq!(status(&p), 0x80_057f);
        assert_eq!(call(&mut p, nr::WAIT4, &[child, BUF, WALL | 1]), 0, "reported once");
        // Registers.
        p.write_bytes(BUF, &[(BUF + 64).to_le_bytes(), 1000u64.to_le_bytes()].concat()).unwrap();
        assert_eq!(call(&mut p, nr::PTRACE, &[GETREGSET, child, NT_PRSTATUS, BUF]), 0);
        assert_eq!(p.read_u32(BUF + 8), Ok(34 * 8));
        assert_eq!(p.read_u32(BUF + 64 + 32 * 8), Ok(0x1234));
        assert_eq!(call(&mut p, nr::PTRACE, &[GETREGSET, child, 0x409, BUF]), -EINVAL);
        // It goes on, and its clone is followed.
        assert_eq!(call(&mut p, nr::PTRACE, &[CONT, child, 0, 0]), 0);
        assert_eq!(call(&mut p, nr::PTRACE, &[CONT, child, 0, 0]), -ESRCH, "running");
        p.swap_proc(0);
        assert!(!p.block_ready(me, &Block::Child(child as i64)), "nothing to report yet");
        assert_eq!(call(&mut p, nr::CLONE, &[0x400]), i64::MIN);
        assert!(p.m.cpu.x[0] > child && !p.threads[0].state.runnable());
        assert!(p.block_ready(me, &Block::Child(child as i64)));
        p.swap_proc(0);
        assert_eq!(call(&mut p, nr::WAIT4, &[child, BUF, WALL]), child as i64);
        assert_eq!(status(&p), 0x3057f);
        assert_eq!(call(&mut p, nr::PTRACE, &[GETEVENTMSG, child, 0, BUF + 8]), 0);
        let vm = p.read_u32(BUF + 8).unwrap() as u64;
        assert_eq!(call(&mut p, nr::WAIT4, &[vm, BUF, WALL]), vm as i64);
        assert_eq!(status(&p), 0x80_057f);
        assert_eq!(p.tracer_of(vm), p.pid);
        // Let go of both.
        for t in [vm, child] {
            assert_eq!(call(&mut p, nr::PTRACE, &[DETACH, t, 0, 0]), 0);
        }
        assert!(p.procs.iter().all(|p| p.threads[0].state.runnable()));
        assert_eq!(call(&mut p, nr::WAIT4, &[vm, BUF, WALL]), -ECHILD);
    }

    #[test]
    fn a_wait_starts_over_and_a_tracer_can_end() {
        let (mut p, child) = pair();
        // Another process of the same parent traces the first, which sleeps.
        let tracer = call(&mut p, nr::CLONE, &[17]) as u64;
        p.procs[0].threads[0].state = TState::Blocked(Block::Signal);
        let pc = p.procs[0].m.cpu.pc;
        p.swap_proc(1);
        assert_eq!(p.pid, tracer);
        // Not another user's.
        p.cred.uid = [10_000; 3];
        assert_eq!(call(&mut p, nr::PTRACE, &[SEIZE, child, 0, 0]), -EPERM);
        assert_eq!(p.may_inspect(child), Err(EPERM));
        p.cred.uid = [0; 3];
        assert_eq!(call(&mut p, nr::PTRACE, &[SEIZE, child, 0, 0]), 0);
        assert_eq!(call(&mut p, nr::PTRACE, &[INTERRUPT, child, 0, 0]), 0);
        assert_eq!(p.procs[0].m.cpu.pc, pc);
        p.exit_process(Term::Code(0));
        assert!(p.traces.is_empty() && p.procs[0].threads[0].state.runnable());
        assert_eq!(p.procs[0].m.cpu.pc, pc - 4);
    }
}
