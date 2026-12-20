//! Control groups, as far as Android's userspace uses them.
//!
//! Android's `init` sets up cgroup hierarchies at boot (`cgroups.json`:
//! `/dev/cpuctl`, `/dev/cpuset`, `/dev/blkio`, `/dev/memcg` and the unified
//! v2 tree at `/sys/fs/cgroup`), and `libprocessgroup` puts every service
//! in a group of its own and later kills a service by reading the group's
//! `cgroup.procs`. Here a cgroup is a real directory (in the per-run `/dev`
//! and `/sys/fs/cgroup` mounts): `mkdir` fills in the controller's control
//! files with the kernel's defaults, and membership is tracked for real so
//! that `cgroup.procs` lists exactly the live processes in the group.
//! Resource limits are accepted and not enforced.

use std::collections::HashMap;

/// The hierarchies HyperFluid provides: (mount point, controllers).
pub const ROOTS: &[(&str, &[&str])] = &[
    ("/dev/blkio", &["blkio"]),
    ("/dev/cpuctl", &["cpu"]),
    ("/dev/cpuset", &["cpuset"]),
    ("/dev/memcg", &["memory"]),
    ("/dev/stune", &["schedtune"]),
    ("/sys/fs/cgroup", &["v2"]),
];

/// `/proc/cgroups`: the controllers the "kernel" has.
pub const PROC_CGROUPS: &str = "#subsys_name\thierarchy\tnum_cgroups\tenabled
cpuset\t1\t1\t1
cpu\t2\t1\t1
cpuacct\t2\t1\t1
blkio\t3\t1\t1
memory\t4\t1\t1
freezer\t0\t1\t1
";

/// The hierarchy `path` is in (its mount point), if any.
pub fn root_of(path: &str) -> Option<&'static str> {
    ROOTS.iter().map(|r| r.0).find(|r| path == *r || path.strip_prefix(r).is_some_and(|rest| rest.starts_with('/')))
}

/// The control files a new cgroup directory gets: (name, contents).
pub fn control_files(root: &str, is_root: bool) -> Vec<(&'static str, &'static str)> {
    let Some((_, ctrls)) = ROOTS.iter().find(|r| r.0 == root) else { return Vec::new() };
    let mut v: Vec<(&str, &str)> = vec![("cgroup.procs", ""), ("tasks", "")];
    for c in *ctrls {
        match *c {
            // (Android mounts it with `noprefix`.)
            "cpuset" => v.extend([
                ("cpus", "0\n"),
                ("mems", "0\n"),
                ("effective_cpus", "0\n"),
                ("cpu_exclusive", "0\n"),
                ("sched_load_balance", "1\n"),
                ("notify_on_release", "0\n"),
            ]),
            "cpu" => v.extend([
                ("cpu.shares", "1024\n"),
                ("cpu.rt_runtime_us", "0\n"),
                ("cpu.rt_period_us", "1000000\n"),
                ("cpu.uclamp.min", "0.00\n"),
                ("cpu.uclamp.max", "max\n"),
                ("cpu.uclamp.latency_sensitive", "0\n"),
                ("notify_on_release", "0\n"),
            ]),
            "blkio" => v.extend([("blkio.weight", "500\n"), ("blkio.bfq.weight", "100\n"), ("notify_on_release", "0\n")]),
            "memory" => v.extend([
                ("memory.limit_in_bytes", "9223372036854771712\n"),
                ("memory.soft_limit_in_bytes", "9223372036854771712\n"),
                ("memory.usage_in_bytes", "0\n"),
                ("memory.swappiness", "60\n"),
                ("memory.move_charge_at_immigrate", "0\n"),
                ("memory.oom_control", "oom_kill_disable 0\nunder_oom 0\n"),
                ("memory.pressure_level", ""),
                ("cgroup.event_control", ""),
                ("notify_on_release", "0\n"),
            ]),
            "schedtune" => v.extend([("schedtune.boost", "0\n"), ("schedtune.prefer_idle", "0\n")]),
            _ => {
                // The unified (v2) hierarchy: no "tasks" file.
                v.retain(|f| f.0 != "tasks");
                v.extend([
                    ("cgroup.controllers", "cpu io memory\n"),
                    ("cgroup.subtree_control", ""),
                    ("cgroup.events", "populated 0\nfrozen 0\n"),
                    ("cgroup.freeze", "0\n"),
                    ("cgroup.kill", ""),
                    ("cgroup.type", "domain\n"),
                ]);
                if is_root {
                    v.retain(|f| !matches!(f.0, "cgroup.freeze" | "cgroup.kill" | "cgroup.type"));
                }
            }
        }
    }
    v
}

/// Which cgroup each process is in, per hierarchy. A process not listed is
/// in the hierarchy's root.
#[derive(Default)]
pub struct Members {
    of: HashMap<(&'static str, u64), String>,
}

impl Members {
    /// Move `pid` into cgroup directory `dir` (of hierarchy `root`).
    pub fn join(&mut self, root: &'static str, pid: u64, dir: &str) {
        if dir == root {
            self.of.remove(&(root, pid));
        } else {
            self.of.insert((root, pid), dir.to_string());
        }
    }

    pub fn group_of(&self, root: &'static str, pid: u64) -> &str {
        self.of.get(&(root, pid)).map_or(root, String::as_str)
    }

    /// Of `pids`, those in `dir`.
    pub fn in_group(&self, root: &'static str, dir: &str, pids: &[u64]) -> Vec<u64> {
        pids.iter().copied().filter(|&p| self.group_of(root, p) == dir).collect()
    }

    /// A child starts in its parent's groups.
    pub fn fork(&mut self, parent: u64, child: u64) {
        let inherited: Vec<_> = self.of.iter().filter(|((_, p), _)| *p == parent).map(|((r, _), d)| (*r, d.clone())).collect();
        for (r, d) in inherited {
            self.of.insert((r, child), d);
        }
    }

    /// A process is gone.
    pub fn exit(&mut self, pid: u64) {
        self.of.retain(|(_, p), _| *p != pid);
    }

    /// `/proc/<pid>/cgroup`.
    pub fn proc_cgroup(&self, pid: u64) -> String {
        let mut s = String::new();
        for (i, (root, ctrls)) in ROOTS.iter().enumerate().rev() {
            let rel = self.group_of(root, pid).strip_prefix(root).unwrap_or("");
            let rel = if rel.is_empty() { "/" } else { rel };
            let (n, names) = if ctrls[0] == "v2" { (0, String::new()) } else { (i + 1, ctrls.join(",")) };
            s += &format!("{n}:{names}:{rel}\n");
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn membership() {
        let mut m = Members::default();
        assert_eq!(root_of("/sys/fs/cgroup/uid_0/pid_7/cgroup.procs"), Some("/sys/fs/cgroup"));
        assert_eq!(root_of("/dev/cpusetx"), None);
        let r = "/sys/fs/cgroup";
        m.join(r, 7, "/sys/fs/cgroup/uid_0/pid_7");
        m.fork(7, 8);
        assert_eq!(m.in_group(r, "/sys/fs/cgroup/uid_0/pid_7", &[1, 7, 8]), [7, 8]);
        assert_eq!(m.in_group(r, r, &[1, 7, 8]), [1]);
        m.exit(7);
        assert_eq!(m.group_of(r, 7), r);
        assert!(m.proc_cgroup(8).starts_with("0::/uid_0/pid_7\n"));
    }
}
