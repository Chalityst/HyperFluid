//! The x86-64 Linux ABI, mapped onto the generic one HyperFluid serves
//! (the AArch64 numbering in [`crate::linux::nr`]).
//!
//! - System call numbers: x86-64 has its own table, plus older calls that
//!   AArch64 never had (`open`, `stat`, `fork`, `dup2`, `poll`, ...); those
//!   become their `*at`/modern forms with the arguments rearranged.
//! - `clone` takes `tls` and `child_tid` in the other order.
//! - `open` flags: O_DIRECT, O_LARGEFILE, O_DIRECTORY and O_NOFOLLOW have
//!   different bits.
//! - `struct stat` and `struct epoll_event` are laid out differently.
//!
//! Calls with no generic counterpart come back as [`X_BASE`] + the x86-64
//! number for the Linux layer to serve itself.

/// Numbers at and above this are x86-only calls (`X_BASE + x86 number`).
pub const X_BASE: u64 = 0x1_0000;
pub const X_POLL: u64 = X_BASE + 7;
pub const X_SELECT: u64 = X_BASE + 23;
pub const X_DUP2: u64 = X_BASE + 33;
pub const X_PAUSE: u64 = X_BASE + 34;
pub const X_ALARM: u64 = X_BASE + 37;
pub const X_GETDENTS: u64 = X_BASE + 78;
pub const X_ARCH_PRCTL: u64 = X_BASE + 158;
pub const X_TIME: u64 = X_BASE + 201;
pub const X_EPOLL_WAIT: u64 = X_BASE + 232;

const AT_FDCWD: u64 = -100i64 as u64;
const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
const AT_REMOVEDIR: u64 = 0x200;

// open flags that differ (x86-64 value, generic value).
const FLAG_MAP: [(u64, u64); 4] = [
    (0o40000, 0o200000),   // O_DIRECT
    (0o100000, 0o400000),  // O_LARGEFILE
    (0o200000, 0o40000),   // O_DIRECTORY
    (0o400000, 0o100000),  // O_NOFOLLOW
];
const FLAG_BITS: u64 = 0o40000 | 0o100000 | 0o200000 | 0o400000;

/// x86-64 open flags to generic ones.
pub fn flags_in(f: u64) -> u64 {
    FLAG_MAP.iter().fold(f & !FLAG_BITS, |acc, &(x, g)| if f & x != 0 { acc | g } else { acc })
}

/// Generic open flags to x86-64 ones (`F_GETFL`).
pub fn flags_out(f: u64) -> u64 {
    FLAG_MAP.iter().fold(f & !FLAG_BITS, |acc, &(x, g)| if f & g != 0 { acc | x } else { acc })
}

/// An x86-64 system call as a generic one: (number, arguments).
pub fn syscall(n: u64, a: [u64; 6]) -> (u64, [u64; 6]) {
    let [a0, a1, a2, a3, a4, a5] = a;
    // Same arguments, another number.
    let same = |g: u64| (g, a);
    match n {
        0 => same(63),   // read
        1 => same(64),   // write
        2 => (56, [AT_FDCWD, a0, flags_in(a1), a2, 0, 0]), // open
        3 => same(57),   // close
        4 => (79, [AT_FDCWD, a0, a1, 0, 0, 0]), // stat
        5 => same(80),   // fstat
        6 => (79, [AT_FDCWD, a0, a1, AT_SYMLINK_NOFOLLOW, 0, 0]), // lstat
        7 => (X_POLL, a),
        8 => same(62),   // lseek
        9 => same(222),  // mmap
        10 => same(226), // mprotect
        11 => same(215), // munmap
        12 => same(214), // brk
        13 => same(134), // rt_sigaction
        14 => same(135), // rt_sigprocmask
        15 => same(139), // rt_sigreturn
        16 => same(29),  // ioctl
        17 => same(67),  // pread64
        18 => same(68),  // pwrite64
        19 => same(65),  // readv
        20 => same(66),  // writev
        21 => (48, [AT_FDCWD, a0, a1, 0, 0, 0]), // access
        22 => (59, [a0, 0, 0, 0, 0, 0]), // pipe
        23 => (X_SELECT, a),
        24 => same(124), // sched_yield
        25 => same(216), // mremap
        26 => same(227), // msync
        27 => same(232), // mincore
        28 => same(233), // madvise
        32 => same(23),  // dup
        33 => (X_DUP2, a),
        34 => (X_PAUSE, a),
        35 => same(101), // nanosleep
        36 => same(102), // getitimer
        37 => (X_ALARM, a),
        38 => same(103), // setitimer
        39 => same(172), // getpid
        40 => same(71),  // sendfile
        41 => same(198), // socket
        42 => same(203), // connect
        43 => same(202), // accept
        44 => same(206), // sendto
        45 => same(207), // recvfrom
        46 => same(211), // sendmsg
        47 => same(212), // recvmsg
        48 => same(210), // shutdown
        49 => same(200), // bind
        50 => same(201), // listen
        51 => same(204), // getsockname
        52 => same(205), // getpeername
        53 => same(199), // socketpair
        54 => same(208), // setsockopt
        55 => same(209), // getsockopt
        56 => (220, [a0, a1, a2, a4, a3, 0]), // clone: tls and child_tid swap
        57 => (220, [17, 0, 0, 0, 0, 0]),     // fork: clone(SIGCHLD)
        58 => (220, [0x4000 | 0x100 | 17, 0, 0, 0, 0, 0]), // vfork: CLONE_VFORK | CLONE_VM | SIGCHLD
        59 => same(221), // execve
        60 => same(93),  // exit
        61 => same(260), // wait4
        62 => same(129), // kill
        63 => same(160), // uname
        72 => {
            // fcntl: F_SETFL (4) carries open flags.
            if a1 == 4 {
                (25, [a0, a1, flags_in(a2), 0, 0, 0])
            } else {
                same(25)
            }
        }
        73 => same(32),  // flock
        74 => same(82),  // fsync
        75 => same(83),  // fdatasync
        76 => same(45),  // truncate
        77 => same(46),  // ftruncate
        78 => (X_GETDENTS, a),
        79 => same(17),  // getcwd
        80 => same(49),  // chdir
        81 => same(50),  // fchdir
        82 => (38, [AT_FDCWD, a0, AT_FDCWD, a1, 0, 0]), // rename
        83 => (34, [AT_FDCWD, a0, a1, 0, 0, 0]), // mkdir
        84 => (35, [AT_FDCWD, a0, AT_REMOVEDIR, 0, 0, 0]), // rmdir
        85 => (56, [AT_FDCWD, a0, 0o1 | 0o100 | 0o1000, a1, 0, 0]), // creat: O_WRONLY|O_CREAT|O_TRUNC
        86 => (37, [AT_FDCWD, a0, AT_FDCWD, a1, 0, 0]), // link
        87 => (35, [AT_FDCWD, a0, 0, 0, 0, 0]), // unlink
        88 => (36, [a0, AT_FDCWD, a1, 0, 0, 0]), // symlink
        89 => (78, [AT_FDCWD, a0, a1, a2, 0, 0]), // readlink
        90 => (53, [AT_FDCWD, a0, a1, 0, 0, 0]), // chmod
        91 => same(52),  // fchmod
        92 => (54, [AT_FDCWD, a0, a1, a2, 0, 0]), // chown
        93 => same(55),  // fchown
        94 => (54, [AT_FDCWD, a0, a1, a2, AT_SYMLINK_NOFOLLOW, 0]), // lchown
        95 => same(166), // umask
        96 => same(169), // gettimeofday
        97 => same(163), // getrlimit
        98 => same(165), // getrusage
        99 => same(179), // sysinfo
        100 => same(153), // times
        101 => same(117), // ptrace
        102 => same(174), // getuid
        103 => same(116), // syslog
        104 => same(176), // getgid
        105 => same(146), // setuid
        106 => same(144), // setgid
        107 => same(175), // geteuid
        108 => same(177), // getegid
        109 => same(154), // setpgid
        110 => same(173), // getppid
        111 => (155, [0, 0, 0, 0, 0, 0]), // getpgrp
        112 => same(157), // setsid
        113 => same(145), // setreuid
        114 => same(143), // setregid
        115 => same(158), // getgroups
        116 => same(159), // setgroups
        117 => same(147), // setresuid
        118 => same(148), // getresuid
        119 => same(149), // setresgid
        120 => same(150), // getresgid
        121 => same(155), // getpgid
        124 => same(156), // getsid
        125 => same(90),  // capget
        126 => same(91),  // capset
        127 => same(136), // rt_sigpending
        128 => same(137), // rt_sigtimedwait
        129 => same(138), // rt_sigqueueinfo
        130 => same(133), // rt_sigsuspend
        131 => same(132), // sigaltstack
        133 => (33, [AT_FDCWD, a0, a1, a2, 0, 0]), // mknod
        135 => same(92),  // personality
        137 => same(43),  // statfs
        138 => same(44),  // fstatfs
        140 => same(141), // getpriority
        141 => same(140), // setpriority
        142 => same(118), // sched_setparam
        143 => same(121), // sched_getparam
        144 => same(119), // sched_setscheduler
        145 => same(120), // sched_getscheduler
        146 => same(125), // sched_get_priority_max
        147 => same(126), // sched_get_priority_min
        148 => same(127), // sched_rr_get_interval
        149 => same(228), // mlock
        150 => same(229), // munlock
        151 => same(230), // mlockall
        152 => same(231), // munlockall
        157 => same(167), // prctl
        158 => (X_ARCH_PRCTL, a),
        160 => same(164), // setrlimit
        161 => same(51),  // chroot
        162 => same(81),  // sync
        164 => same(170), // settimeofday
        165 => same(40),  // mount
        166 => same(39),  // umount2
        169 => same(142), // reboot
        170 => same(161), // sethostname
        171 => same(162), // setdomainname
        175 => same(105), // init_module
        176 => same(106), // delete_module
        186 => same(178), // gettid
        187 => same(213), // readahead
        188..=199 => same(n - 183), // setxattr .. fremovexattr (5..16)
        200 => same(130), // tkill
        201 => (X_TIME, a),
        202 => same(98),  // futex
        203 => same(122), // sched_setaffinity
        204 => same(123), // sched_getaffinity
        206 => same(0),   // io_setup
        207 => same(1),   // io_destroy
        208 => same(4),   // io_getevents
        209 => same(2),   // io_submit
        210 => same(3),   // io_cancel
        213 => (20, [0, 0, 0, 0, 0, 0]), // epoll_create
        217 => same(61),  // getdents64
        218 => same(96),  // set_tid_address
        219 => same(128), // restart_syscall
        221 => same(223), // fadvise64
        222 => same(107), // timer_create
        223 => same(110), // timer_settime
        224 => same(108), // timer_gettime
        225 => same(109), // timer_getoverrun
        226 => same(111), // timer_delete
        227 => same(112), // clock_settime
        228 => same(113), // clock_gettime
        229 => same(114), // clock_getres
        230 => same(115), // clock_nanosleep
        231 => same(94),  // exit_group
        232 => (X_EPOLL_WAIT, a),
        233 => same(21),  // epoll_ctl
        234 => same(131), // tgkill
        247 => same(95),  // waitid
        251 => same(30),  // ioprio_set
        252 => same(31),  // ioprio_get
        253 => (26, [0, 0, 0, 0, 0, 0]), // inotify_init
        254 => same(27),  // inotify_add_watch
        255 => same(28),  // inotify_rm_watch
        257 => (56, [a0, a1, flags_in(a2), a3, 0, 0]), // openat
        258 => same(34),  // mkdirat
        259 => same(33),  // mknodat
        260 => same(54),  // fchownat
        262 => same(79),  // newfstatat
        263 => same(35),  // unlinkat
        264 => same(38),  // renameat
        265 => same(37),  // linkat
        266 => same(36),  // symlinkat
        267 => same(78),  // readlinkat
        268 => same(53),  // fchmodat
        269 => same(48),  // faccessat
        270 => same(72),  // pselect6
        271 => same(73),  // ppoll
        272 => same(97),  // unshare
        273 => same(99),  // set_robust_list
        274 => same(100), // get_robust_list
        275 => same(76),  // splice
        276 => same(77),  // tee
        277 => same(84),  // sync_file_range
        278 => same(75),  // vmsplice
        280 => same(88),  // utimensat
        281 => same(22),  // epoll_pwait
        282 => (74, [a0, a1, a2, 0, 0, 0]), // signalfd
        283 => same(85),  // timerfd_create
        284 => (19, [a0, 0, 0, 0, 0, 0]), // eventfd
        285 => same(47),  // fallocate
        286 => same(86),  // timerfd_settime
        287 => same(87),  // timerfd_gettime
        288 => same(242), // accept4
        289 => same(74),  // signalfd4
        290 => same(19),  // eventfd2
        291 => same(20),  // epoll_create1
        292 => same(24),  // dup3
        293 => same(59),  // pipe2
        294 => same(26),  // inotify_init1
        295 => same(69),  // preadv
        296 => same(70),  // pwritev
        297 => same(240), // rt_tgsigqueueinfo
        298 => same(241), // perf_event_open
        299 => same(243), // recvmmsg
        300 => same(262), // fanotify_init
        301 => same(263), // fanotify_mark
        302 => same(261), // prlimit64
        303 => same(264), // name_to_handle_at
        304 => same(265), // open_by_handle_at
        305 => same(266), // clock_adjtime
        306 => same(267), // syncfs
        307 => same(269), // sendmmsg
        308 => same(268), // setns
        309 => same(168), // getcpu
        310 => same(270), // process_vm_readv
        311 => same(271), // process_vm_writev
        312 => same(272), // kcmp
        313 => same(273), // finit_module
        314 => same(274), // sched_setattr
        315 => same(275), // sched_getattr
        316 => same(276), // renameat2
        317 => same(277), // seccomp
        318 => same(278), // getrandom
        319 => same(279), // memfd_create
        321 => same(280), // bpf
        322 => same(281), // execveat
        323 => same(282), // userfaultfd
        324 => same(283), // membarrier
        325 => same(284), // mlock2
        326 => same(285), // copy_file_range
        327 => same(286), // preadv2
        328 => same(287), // pwritev2
        329 => same(288), // pkey_mprotect
        330 => same(289), // pkey_alloc
        331 => same(290), // pkey_free
        332 => same(291), // statx
        333 => same(292), // io_pgetevents
        334 => same(293), // rseq
        // From pidfd_send_signal (424) on, every architecture shares the numbers.
        424.. => same(n),
        _ => (X_BASE + n, [a0, a1, a2, a3, a4, a5]),
    }
}

/// `struct stat` as x86-64 lays it out (144 bytes).
pub fn stat_bytes(generic: &[u8]) -> Vec<u8> {
    // Generic (AArch64) layout: dev 0, ino 8, mode 16 (u32), nlink 20 (u32),
    // uid 24, gid 28, rdev 32, pad 40, size 48, blksize 56 (i32), pad 60,
    // blocks 64, atime 72, atime_ns 80, mtime 88, mtime_ns 96, ctime 104,
    // ctime_ns 112, unused 120.
    let u64_at = |k: usize| u64::from_le_bytes(generic[k..k + 8].try_into().unwrap());
    let u32_at = |k: usize| u32::from_le_bytes(generic[k..k + 4].try_into().unwrap());
    let mut b = Vec::with_capacity(144);
    b.extend(u64_at(0).to_le_bytes()); // st_dev
    b.extend(u64_at(8).to_le_bytes()); // st_ino
    b.extend((u32_at(20) as u64).to_le_bytes()); // st_nlink
    b.extend(u32_at(16).to_le_bytes()); // st_mode
    b.extend(u32_at(24).to_le_bytes()); // st_uid
    b.extend(u32_at(28).to_le_bytes()); // st_gid
    b.extend(0u32.to_le_bytes()); // pad
    b.extend(u64_at(32).to_le_bytes()); // st_rdev
    b.extend(u64_at(48).to_le_bytes()); // st_size
    b.extend((u32_at(56) as i32 as i64).to_le_bytes()); // st_blksize
    b.extend(u64_at(64).to_le_bytes()); // st_blocks
    for k in [72, 80, 88, 96, 104, 112] {
        b.extend(u64_at(k).to_le_bytes()); // times
    }
    b.extend([0u8; 24]); // unused
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_flags_round_trip() {
        let x86 = 0o2 | 0o100 | 0o200000 | 0o400000 | 0o2000000; // O_RDWR|O_CREAT|O_DIRECTORY|O_NOFOLLOW|O_CLOEXEC
        let g = flags_in(x86);
        assert_eq!(g, 0o2 | 0o100 | 0o40000 | 0o100000 | 0o2000000);
        assert_eq!(flags_out(g), x86);
    }

    #[test]
    fn legacy_calls_become_at_calls() {
        assert_eq!(syscall(2, [0x1000, 0o200000, 0, 0, 0, 0]), (56, [AT_FDCWD, 0x1000, 0o40000, 0, 0, 0]));
        assert_eq!(syscall(56, [1, 2, 3, 4, 5, 0]), (220, [1, 2, 3, 5, 4, 0]));
        assert_eq!(syscall(188, [0; 6]).0, 5);
        assert_eq!(syscall(199, [0; 6]).0, 16);
    }
}
