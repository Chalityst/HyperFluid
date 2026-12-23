// What a kernel costs: system calls, page faults, processes, several
// processors. As /init of `hf linux`, or in today's HyperFluid (with an
// argument): the same program for both.
// (`long` has 32 bits in a Windows compiler.)
typedef unsigned long long u64;
typedef long long i64;
static inline i64 sys(i64 n, i64 a, i64 b, i64 c, i64 d, i64 e, i64 f) {
    register i64 r10 __asm__("r10") = d;
    register i64 r8 __asm__("r8") = e;
    register i64 r9 __asm__("r9") = f;
    i64 r;
    __asm__ volatile("syscall" : "=a"(r) : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8), "r"(r9) : "rcx", "r11", "memory");
    return r;
}
#define S(n, a, b, c) sys(n, (i64)(a), (i64)(b), (i64)(c), 0, 0, 0)
enum { READ = 0, WRITE = 1, OPEN = 2, CLOSE = 3, MMAP = 9, MUNMAP = 11, PIPE = 22, YIELD = 24, FORK = 57, EXIT = 60, WAIT = 61, GETPPID = 110, REBOOT = 169, CLOCK = 228 };

static u64 now(void) {
    u64 t[2];
    S(CLOCK, 1, t, 0);
    return t[0] * 1000000000 + t[1];
}

static int out;
// "name  <ns with one decimal> ns", one line and one write.
static void tell(const char *name, u64 ns, u64 n) {
    char b[96];
    int k = 0;
    while (name[k]) { b[k] = name[k]; k++; }
    while (k < 44) b[k++] = ' ';
    u64 v = ns * 10 / n;
    char d[24];
    int m = 0;
    do { d[m++] = '0' + v % 10; v /= 10; } while (v || m < 2);
    for (int i = m; i < 12; i++) b[k++] = ' ';
    while (m > 1) b[k++] = d[--m];
    b[k++] = '.'; b[k++] = d[0];
    b[k++] = ' '; b[k++] = 'n'; b[k++] = 's'; b[k++] = '\n';
    S(WRITE, out, b, k);
}

static void calls(int n) {
    for (int i = 0; i < n; i++) S(GETPPID, 0, 0, 0);
}

static u64 spin(u64 n) {
    u64 x = 1;
    for (u64 i = 0; i < n; i++) __asm__ volatile("imul $3, %0, %0" : "+r"(x));
    return x;
}

// `k` processes at once, each doing `n` of something. Time for all.
static u64 many(int k, void (*f)(int), int n) {
    int go[2];
    char c = 0;
    S(PIPE, go, 0, 0);
    for (int i = 0; i < k; i++)
        if (S(FORK, 0, 0, 0) == 0) {
            S(READ, go[0], &c, 1);
            f(n);
            S(EXIT, 0, 0, 0);
        }
    u64 t = now();
    char all[16] = {0};
    S(WRITE, go[1], all, k);
    for (int i = 0; i < k; i++) sys(WAIT, -1, 0, 0, 0, 0, 0);
    t = now() - t;
    S(CLOSE, go[0], 0, 0);
    S(CLOSE, go[1], 0, 0);
    return t;
}

static void work(int n) { spin((u64)n * 1000); }

static void faults(int n) {
    for (int r = 0; r < n; r++) {
        char *p = (char *)sys(MMAP, 0, 1 << 22, 3, 0x22, -1, 0);
        for (int i = 0; i < 1024; i++) p[i * 4096] = 1;
        S(MUNMAP, p, 1 << 22, 0);
    }
}

void bench(i64 *sp) {
    int init = sp[0] < 2 || S(39, 0, 0, 0) == 1 && sp[0] < 3 && *(char *)sp[2] != 'x';
    out = 1;
    if (init) out = S(OPEN, "/dev/kmsg", 1, 0);
    u64 t;
    calls(1000);
    t = now(); calls(300000); tell("BENCH system call", now() - t, 300000);
    t = now();
    for (int i = 0; i < 50000; i++) S(CLOSE, S(OPEN, "/dev/null", 0, 0), 0, 0);
    tell("BENCH open and close a file", now() - t, 50000);
    t = now(); faults(16); tell("BENCH new page of memory", now() - t, 16 * 1024);
    t = now();
    for (int i = 0; i < 500; i++) {
        if (S(FORK, 0, 0, 0) == 0) S(EXIT, 0, 0, 0);
        sys(WAIT, -1, 0, 0, 0, 0, 0);
    }
    tell("BENCH start and end a process", now() - t, 500);
    int a[2], b[2];
    char c = 1;
    S(PIPE, a, 0, 0); S(PIPE, b, 0, 0);
    if (S(FORK, 0, 0, 0) == 0) {
        for (int i = 0; i < 20000; i++) { S(READ, a[0], &c, 1); S(WRITE, b[1], &c, 1); }
        S(EXIT, 0, 0, 0);
    }
    t = now();
    for (int i = 0; i < 20000; i++) { S(WRITE, a[1], &c, 1); S(READ, b[0], &c, 1); }
    tell("BENCH message there and back", now() - t, 20000);
    sys(WAIT, -1, 0, 0, 0, 0, 0);
    tell("BENCH 4 programs: system call (each)", many(4, calls, 200000), 200000);
    tell("BENCH 4 programs: new page (each)", many(4, faults, 8), 8 * 1024);
    tell("BENCH 1 program: pure work, all", many(1, work, 300000), 1);
    tell("BENCH 4 programs: pure work, all", many(4, work, 300000), 1);
    if (init) S(REBOOT, 0xfee1dead, 672274793, 0x1234567);
    S(231, 0, 0, 0);
}
