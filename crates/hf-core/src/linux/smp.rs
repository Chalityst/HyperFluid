//! Threads on several processors (`HF_CPUS`, see [`crate::hv`]).
//!
//! All of HyperFluid's Linux stays on this one thread; the processors only
//! run programs. One round of the loop takes a processor that stopped, makes
//! its thread the running one, does what it asks for and lets it go on, and
//! gives free processors to threads that can run. Threads of one program run
//! beside each other too: whenever something was done that takes pages from
//! a program, its threads on other processors are stopped before anyone goes
//! on ([`crate::hv::sync`]).
//!
//! The guest's clock goes with the host's then, as programs read it at any
//! time; it jumps over idle time only while nothing runs.

use super::*;
use crate::hv;

#[derive(Default)]
pub(super) struct Smp {
    /// The process and thread on each processor.
    on: Vec<Option<(u64, u64)>>,
    /// What each processor's thread has used of its slice.
    used: Vec<u64>,
    /// A thread became able to run since processors were last given out.
    pub(super) woke: bool,
    /// The processor looked at last.
    last: usize,
    /// When something is due (by the guest's clock).
    due: u64,
}

/// How the whole run ends.
type End = Result<Outcome, Fault>;

/// Timers and the host's window and network are looked at this often (ns).
const LOOK: u64 = 1_000_000;

impl Process {
    pub(super) fn run_smp(&mut self, out: &mut dyn Write, budget: u64) -> End {
        if self.smp.on.is_empty() {
            // (One more, for translated programs: they run on this thread.)
            self.smp.on.resize(hv::cpus() + 1, None);
            self.smp.used.resize(hv::cpus() + 1, 0);
            hv::set_clock(self.clock.get(), self.wall_base);
        }
        let end = self.rounds(out, budget);
        for pid in self.smp.on.clone().into_iter().flatten().map(|x| x.0) {
            self.land(pid);
        }
        let _ = out.flush();
        end
    }

    fn rounds(&mut self, out: &mut dyn Write, mut budget: u64) -> End {
        self.smp.woke = true;
        loop {
            if budget == 0 {
                return Ok(Outcome::Stopped(Exit::Limit));
            }
            if let Some(f) = self.halt.take() {
                return Ok(match f {
                    Flow::Exit(c) => Outcome::Exited(c),
                    Flow::Signal(s) => Outcome::Signaled(s),
                    _ => unreachable!(),
                });
            }
            if crate::vdso::unset() {
                hv::show_clock(self.wall_base);
            }
            self.clock.set(hv::clock().max(self.clock.get()));
            let stopped = hv::finished(self.smp.last);
            if let Some(i) = stopped {
                self.smp.last = i;
                if let Err(end) = self.serve(i, out, &mut budget) {
                    return end;
                }
            }
            let news = self.news();
            let room = hv::flying() < hv::cpus();
            if !(news && room) && self.clock.get() < self.smp.due {
                if stopped.is_none() {
                    // Everyone runs, or nobody can.
                    let next = if room { self.smp.due - self.clock.get() } else { LOOK };
                    hv::wait(next.min(LOOK));
                }
                continue;
            }
            if self.host_input() {
                self.halt = Some(Flow::Exit(0)); // the window was closed
            }
            self.fire_alarms();
            crate::inet::poll();
            self.wake_ready();
            if self.halt.is_some() {
                continue;
            }
            self.smp.due = self.clock.get() + LOOK;
            if let Err(end) = self.give_out(out, &mut budget) {
                return end;
            }
            if hv::flying() == 0 && !self.news() && self.halt.is_none() {
                let next = self.next_deadline();
                if !self.rest(next) {
                    return Ok(Outcome::Deadlock);
                }
            }
        }
    }

    /// May a thread have become able to run?
    fn news(&self) -> bool {
        let w = &self.waits;
        self.smp.woke || !w.fresh.is_empty() || !w.poked.is_empty() || crate::waits::any_changed()
    }

    /// Nothing runs, and nothing can before `next`: wait, or (off screen, and
    /// while Android boots) let the clock jump there. As [`Process::idle`].
    fn rest(&mut self, next: Option<u64>) -> bool {
        self.smp.due = 0;
        let now = self.clock.get();
        if !(crate::input::active() && self.boot_done) && !crate::inet::expecting() {
            return match next {
                Some(d) => {
                    if d > now {
                        self.clock.set(d);
                        hv::set_clock(d, self.wall_base);
                    }
                    true
                }
                None => false,
            };
        }
        let most = if crate::input::pending() { 4_000_000 } else { 100_000_000 };
        let wait = next.map_or(most, |d| d.saturating_sub(now).min(most));
        if wait >= LOOK {
            crate::hostgl::wait(wait);
        } else {
            hv::wait(wait);
        }
        self.input_due = 0;
        true
    }

    /// Free processors go to the threads whose turn it is.
    fn give_out(&mut self, out: &mut dyn Write, budget: &mut u64) -> Result<(), End> {
        while hv::flying() < hv::cpus() && self.halt.is_none() && *budget > 0 {
            self.smp.woke = false;
            if !self.pick_next() {
                break;
            }
            let i = if self.x64() { hv::free(&self.m.cpu).expect("a free processor") } else { hv::cpus() };
            self.smp.used[i] = 0;
            self.go(i, out, budget)?;
            self.smp.woke = true; // (there may be more)
            if i == hv::cpus() {
                break; // (that took a while: look at everything else)
            }
        }
        Ok(())
    }

    /// Processor `i` stopped: do what its thread needs, and let it go on.
    fn serve(&mut self, i: usize, out: &mut dyn Write, budget: &mut u64) -> Result<(), End> {
        let (pid, tid) = self.smp.on[i].expect("a thread");
        self.make_current(pid, tid);
        let start = self.m.retired;
        let Some(res) = hv::complete(i, &mut self.m) else { return Ok(()) };
        self.threads[self.cur].flying = false;
        self.smp.on[i] = None;
        self.count(i, start, budget);
        if self.act(out, res)? && self.smp.used[i] < SLICE {
            self.go(i, out, budget)
        } else {
            self.smp.woke = true; // (its processor is free)
            Ok(())
        }
    }

    fn count(&mut self, i: usize, start: u64, budget: &mut u64) {
        let ran = self.m.retired - start;
        self.smp.used[i] += ran;
        *budget = budget.saturating_sub(ran);
    }

    fn make_current(&mut self, pid: u64, tid: u64) {
        match self.proc_at(pid) {
            Some(Some(k)) => self.swap_proc(k),
            Some(None) => {}
            None => unreachable!("process {pid} went while it ran"),
        }
        let t = self.threads.iter().position(|t| t.tid == tid).expect("its thread");
        self.switch_to(t);
    }

    /// What the running thread stopped for. True if it can go on.
    fn act(&mut self, out: &mut dyn Write, res: Result<Exit, Fault>) -> Result<bool, End> {
        let flow = match res {
            Ok(Exit::Limit) => Flow::Keep,
            res => self.stopped(out, res)?,
        };
        self.follow(flow)
    }

    fn follow(&mut self, flow: Flow) -> Result<bool, End> {
        let on = match flow {
            Flow::Ret(r) => {
                self.m.cpu.x[0] = r as u64;
                true
            }
            Flow::Keep => true,
            Flow::Yield(r) => {
                self.m.cpu.x[0] = r as u64;
                false
            }
            Flow::Switch => false,
            Flow::Exit(c) => return Err(Ok(Outcome::Exited(c))),
            Flow::Signal(s) => return Err(Ok(Outcome::Signaled(s))),
        };
        hv::sync(&self.m);
        Ok(on)
    }

    /// Let the running thread go on, on processor `i`.
    fn go(&mut self, i: usize, out: &mut dyn Write, budget: &mut u64) -> Result<(), End> {
        loop {
            // Pending signals are delivered before the thread runs on.
            let on = if let Some(flow) = self.take_signal() {
                self.follow(flow)?
            } else {
                let slice = (*budget).min(SLICE - self.smp.used[i].min(SLICE - 1));
                let start = self.m.retired;
                let res = if self.x64() {
                    if i == hv::cpus() {
                        self.smp.woke = true; // it became one just now
                        return Ok(());
                    }
                    match hv::start(i, &mut self.m, slice) {
                        Ok(()) => {
                            self.threads[self.cur].flying = true;
                            self.smp.on[i] = Some((self.pid, self.tid()));
                            return Ok(());
                        }
                        Err(f) => Err(f),
                    }
                } else {
                    self.m.run(slice) // (translated: on this thread)
                };
                self.count(i, start, budget);
                self.act(out, res)?
            };
            if !on || self.smp.used[i] >= SLICE || *budget == 0 {
                self.smp.woke = true;
                return Ok(());
            }
        }
    }

    /// Take process `pid`'s threads off the processors. What they stopped
    /// for is dropped: they will ask again.
    pub(super) fn land(&mut self, pid: u64) {
        if !self.smp.on.iter().flatten().any(|x| x.0 == pid) {
            return;
        }
        let (was, cur) = (self.pid, self.cur);
        let at = self.proc_at(pid);
        if let Some(Some(k)) = at {
            self.swap_proc(k);
        }
        let own = self.cur;
        for i in 0..self.smp.on.len() {
            let Some((_, tid)) = self.smp.on[i].filter(|x| x.0 == pid) else { continue };
            self.make_current(pid, tid);
            let res = loop {
                hv::recall(i);
                if let Some(r) = hv::complete(i, &mut self.m) {
                    break r;
                }
            };
            if matches!(res, Ok(Exit::Svc(_))) {
                self.m.cpu.pc -= self.m.cpu.syscall_len();
            }
            self.threads[self.cur].flying = false;
            self.smp.on[i] = None;
        }
        self.switch_to(own);
        if let Some(Some(k)) = at {
            self.swap_proc(k);
        }
        debug_assert_eq!((was, cur), (self.pid, self.cur));
        self.smp.woke = true;
    }

    /// Stop every processor once (its thread goes on soon).
    pub(super) fn stop_all(&self) {
        for i in (0..self.smp.on.len()).filter(|&i| self.smp.on[i].is_some()) {
            hv::recall(i);
        }
    }

    /// Process `pid` got a signal: those of its threads that run should see.
    pub(super) fn nudge(&self, pid: u64) {
        for i in (0..self.smp.on.len()).filter(|&i| self.smp.on[i].is_some_and(|x| x.0 == pid)) {
            hv::recall(i);
        }
    }
}
