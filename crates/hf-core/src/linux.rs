//! Minimal Linux/AArch64 user-mode syscall layer.
//!
//! Android apps are Linux processes, so emulating the syscall ABI (number in
//! X8, args in X0..X5, result in X0) is the first step toward running bionic
//! binaries directly, before any full-system (kernel + devices) emulation.

use std::io::Write;

use crate::machine::{Exit, Fault, Machine};

const SYS_WRITE: u64 = 64;
const SYS_EXIT: u64 = 93;
const SYS_EXIT_GROUP: u64 = 94;
const ENOSYS: i64 = 38;
const EBADF: i64 = 9;
const EFAULT: i64 = 14;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The guest called `exit`/`exit_group` with this status.
    Exited(i32),
    /// The guest stopped on BRK/HLT, or the instruction budget ran out.
    Stopped(Exit),
}

/// Run `m` as a Linux user process, routing fd 1/2 writes to `out`.
pub fn run(m: &mut Machine, out: &mut dyn Write, mut budget: u64) -> Result<Outcome, Fault> {
    loop {
        let start = m.retired;
        let exit = m.run(budget)?;
        budget = budget.saturating_sub(m.retired - start);
        let Exit::Svc(_) = exit else {
            return Ok(Outcome::Stopped(exit));
        };
        let nr = m.cpu.x[8];
        let [a0, a1, a2] = [m.cpu.x[0], m.cpu.x[1], m.cpu.x[2]];
        let ret: i64 = match nr {
            SYS_EXIT | SYS_EXIT_GROUP => return Ok(Outcome::Exited(a0 as i32)),
            SYS_WRITE => match (a0, m.mem.slice(a1, a2 as usize)) {
                (1 | 2, Ok(buf)) => {
                    let _ = out.write_all(buf);
                    a2 as i64
                }
                (1 | 2, Err(_)) => -EFAULT,
                _ => -EBADF,
            },
            _ => -ENOSYS,
        };
        m.cpu.x[0] = ret as u64;
    }
}
