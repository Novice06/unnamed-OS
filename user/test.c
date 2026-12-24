/*
 * utest.c : userspace test suite for the syscall layer.
 *
 * Build it as /bin/test:   $(MUSL_CC) $(USER_CFLAGS) test.c -o $(OUTPUT_BIN)/test
 * init.c runs it with:     execve("/bin/test", {"/bin/test", "--once"}, ...)
 * With "--once" it exits with 0 (all good) or 1; without it, it idles forever.
 *
 * It only needs: open, close, read, write, writev, fork, execve, wait4,
 * ioctl, exit_group (+ what musl does at startup). Missing syscalls are
 * reported by the "syscall_inventory" test instead of making everything fail.
 *
 * Output goes through write(1) directly (no stdio buffering).
 * The same file also runs on a real Linux to check the tests themselves:
 *   gcc -O2 -DHOST_TEST test.c -o /tmp/utest && rm -f /tmp/ut_* && /tmp/utest
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#ifdef HOST_TEST
#define ROOT    "/tmp/ut_"
#define CONSOLE "/dev/null"
#else
#define ROOT    "/"
#define CONSOLE "/dev/console"
#endif
#define FP(name) ROOT name /* path of a scratch file */

/* the bad-pointer tests pass invalid pointers on purpose */
#pragma GCC diagnostic ignored "-Wnonnull"
#pragma GCC diagnostic ignored "-Wstringop-overflow"
#pragma GCC diagnostic ignored "-Wstringop-overread"

enum { T_FAIL = 0, T_PASS = 1, T_SKIP = 2 };

static char *self_path;
static int g_argc;
static char **g_argv;

/* ------------------------------------------------------------ harness */

static void say(const char *fmt, ...)
{
    char buf[256];
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, sizeof buf, fmt, ap);
    va_end(ap);
    if (n > (int)sizeof buf - 1)
        n = (int)sizeof buf - 1;
    if (n > 0) {
        ssize_t r = write(1, buf, (size_t)n);
        (void)r;
    }
}

static const char *errname(int e)
{
    switch (e) {
    case 0:       return "none";
    case EPERM:   return "EPERM";
    case ENOENT:  return "ENOENT";
    case ECHILD:  return "ECHILD";
    case EBADF:   return "EBADF";
    case ENOMEM:  return "ENOMEM";
    case EACCES:  return "EACCES";
    case EFAULT:  return "EFAULT";
    case EEXIST:  return "EEXIST";
    case ENOTDIR: return "ENOTDIR";
    case EISDIR:  return "EISDIR";
    case EINVAL:  return "EINVAL";
    case EMFILE:  return "EMFILE";
    case ENOTTY:  return "ENOTTY";
    case ENOSYS:  return "ENOSYS";
    case ENOEXEC: return "ENOEXEC";
    default:      return "?";
    }
}

#define FAILF(...)                                      \
    do {                                                \
        say("    FAIL line %d: ", __LINE__);            \
        say(__VA_ARGS__);                               \
        say("\n");                                      \
        return T_FAIL;                                  \
    } while (0)

#define EXPECT(cond)                                                          \
    do {                                                                      \
        if (!(cond))                                                          \
            FAILF("%s (errno=%d %s)", #cond, errno, errname(errno));          \
    } while (0)

/* the call must fail with -1 and exactly this errno */
#define EXPECT_ERR(call, want)                                                \
    do {                                                                      \
        errno = 0;                                                            \
        long r_ = (long)(call);                                               \
        int e_ = errno;                                                       \
        if (r_ != -1 || e_ != (want))                                         \
            FAILF("%s: got %ld errno=%d(%s), want -1 errno=%d(%s)", #call,    \
                  r_, e_, errname(e_), (want), errname(want));                \
    } while (0)

/* ------------------------------------------------------------ helpers */

static unsigned char pat(size_t i)
{
    return (unsigned char)((i * 131u + 7u) ^ (i >> 8));
}

static int write_all(int fd, const void *buf, size_t n)
{
    const char *p = buf;
    while (n) {
        ssize_t w = write(fd, p, n);
        if (w <= 0)
            return -1;
        p += w;
        n -= (size_t)w;
    }
    return 0;
}

static int make_file(const char *path, const char *data, mode_t mode)
{
    int fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, mode);
    if (fd < 0)
        return -1;
    int rc = write_all(fd, data, strlen(data));
    close(fd);
    return rc;
}

/* children poll for a file instead of sleeping (no sleep syscall needed) */
static int wait_for_file(const char *path)
{
    for (long i = 0; i < 5000000; i++) {
        int fd = open(path, O_RDONLY);
        if (fd >= 0) {
            close(fd);
            return 0;
        }
    }
    return -1;
}

/* exit code of a child, or <= -1000 if it did not exit normally */
static int reap(pid_t pid)
{
    int st = 0;
    pid_t r = waitpid(pid, &st, 0);
    if (r != pid)
        return -1000;
    if (!WIFEXITED(st))
        return -1001;
    return WEXITSTATUS(st);
}

/* Runs body() in a child and polls for its result: a test that blocks forever
 * (lost wake-up, missing EOF) becomes a FAIL instead of freezing the suite.
 *
 * The guard declares a hang only after GUARD_POLLS polls WITHOUT PROGRESS: a body
 * calls guard_progress() whenever it completes a step, so a slow run (a loaded
 * machine, many forks under emulation) is not mistaken for a deadlock. */
#define GUARD_POLLS    4000000L
#define GUARD_PROGRESS FP("t_guard_prog")

static long count_bytes(const char *path); /* defined with the signal tests */

static void guard_progress(void)
{
    int fd = open(GUARD_PROGRESS, O_CREAT | O_WRONLY | O_APPEND, 0644);
    if (fd >= 0) {
        ssize_t r = write(fd, "x", 1);
        (void)r;
        close(fd);
    }
}

static int guarded(int (*body)(void))
{
    make_file(GUARD_PROGRESS, "", 0644);
    pid_t p = fork();
    if (p < 0)
        FAILF("fork failed (errno=%d)", errno);
    if (p == 0)
        _exit(body() == T_PASS ? 0 : 1);

    long quiet = 0, last = 0;
    while (quiet < GUARD_POLLS) {
        int st = 0;
        pid_t r = waitpid(p, &st, WNOHANG);
        if (r == p)
            return (WIFEXITED(st) && WEXITSTATUS(st) == 0) ? T_PASS : T_FAIL;
        if (r < 0)
            FAILF("waitpid failed (errno=%d)", errno);
        if (++quiet % 4096 == 0) {
            long now = count_bytes(GUARD_PROGRESS);
            if (now != last) {
                last = now;
                quiet = 0;
            }
        }
    }
    FAILF("no progress for %ld polls (last progress mark: %ld): the test is blocked "
          "(lost wake-up? missing EOF?)", GUARD_POLLS, last);
}

static unsigned char wbuf[20000];
static unsigned char rbuf[20000];
static volatile unsigned char bss_probe[40000]; /* never written: must be zero */

static volatile int g_data = 1; /* .data */
static volatile int g_bss;      /* .bss  */
static volatile unsigned char g_big[30000];

/* ------------------------------------------------- 1. process start-up */

static int t_stack_auxv(void)
{
    EXPECT(g_argc >= 1);
    EXPECT(g_argv[g_argc] == NULL);
    /* argc sits at a 16-byte aligned address: argv is at 8 mod 16 */
    if (((uintptr_t)g_argv & 15) != 8)
        FAILF("initial stack is not 16-byte aligned (argv=%p)", (void *)g_argv);
    EXPECT(getauxval(AT_PAGESZ) == 4096);
    EXPECT(getauxval(AT_RANDOM) != 0);
    EXPECT(getauxval(AT_ENTRY) != 0);
    if (getauxval(AT_PHDR) == 0 || getauxval(AT_PHNUM) == 0)
        FAILF("AT_PHDR/AT_PHNUM are 0 (musl needs them to find PT_TLS)");
    return T_PASS;
}

static int t_bss_zero(void)
{
    for (size_t i = 0; i < sizeof bss_probe; i++)
        if (bss_probe[i])
            FAILF("bss byte %zu = %u (frames given to user must be zeroed)", i, bss_probe[i]);
    return T_PASS;
}

/* report-only: which common syscalls are still ENOSYS */
static int t_inventory(void)
{
    static const struct { long nr; const char *name; } probes[] = {
        {4, "stat"},  {5, "fstat"},     {8, "lseek"},       {9, "mmap"},
        {10, "mprotect"}, {11, "munmap"}, {12, "brk"},      {13, "rt_sigaction"},
        {14, "rt_sigprocmask"}, {17, "pread64"}, {18, "pwrite64"}, {19, "readv"},
        {22, "pipe"}, {24, "sched_yield"}, {32, "dup"},     {33, "dup2"},
        {35, "nanosleep"}, {39, "getpid"}, {63, "uname"},   {72, "fcntl"},
        {79, "getcwd"}, {80, "chdir"},  {83, "mkdir"},      {87, "unlink"},
        {102, "getuid"}, {110, "getppid"}, {186, "gettid"}, {202, "futex"},
        {217, "getdents64"}, {228, "clock_gettime"}, {262, "newfstatat"},
        {292, "dup3"}, {293, "pipe2"}, {62, "kill"}, {127, "rt_sigpending"},
        {200, "tkill"}, {234, "tgkill"},
    };
    int missing = 0;
    say("    missing:");
    for (size_t i = 0; i < sizeof probes / sizeof probes[0]; i++) {
        errno = 0;
        long r = syscall(probes[i].nr, -1L, 0L, 0L, 0L, 0L, 0L);
        if (r == -1 && errno == ENOSYS) {
            say(" %s(%ld)", probes[i].name, probes[i].nr);
            missing++;
        }
    }
    say("%s\n", missing ? "" : " none");
    return T_PASS;
}

/* ------------------------------------------------------- 2. files / vfs */

static int t_open_errors(void)
{
    char buf[8];
    int fd;

    EXPECT_ERR(open("/does/not/exist", O_RDONLY), ENOENT);
    EXPECT_ERR(open(FP("t_missing"), O_RDONLY), ENOENT);
    EXPECT_ERR(open("", O_RDONLY), ENOENT);
    EXPECT_ERR(open("/", O_WRONLY), EISDIR);
    EXPECT_ERR(open("/", O_RDWR), EISDIR);
    EXPECT_ERR(open(CONSOLE, O_RDONLY | O_DIRECTORY), ENOTDIR);
    EXPECT_ERR(open("/no_such_dir/f", O_CREAT | O_WRONLY, 0644), ENOENT);

    fd = open(FP("t_ex"), O_CREAT | O_EXCL | O_WRONLY, 0644);
    EXPECT(fd >= 0);
    EXPECT(close(fd) == 0);
    EXPECT_ERR(open(FP("t_ex"), O_CREAT | O_EXCL | O_WRONLY, 0644), EEXIST);
    EXPECT_ERR(open(FP("t_ex/x"), O_RDONLY), ENOTDIR);

    /* access modes are enforced */
    fd = open(FP("t_ex"), O_RDONLY);
    EXPECT(fd >= 0);
    EXPECT_ERR(write(fd, "x", 1), EBADF);
    EXPECT(close(fd) == 0);

    fd = open(FP("t_ex"), O_WRONLY);
    EXPECT(fd >= 0);
    EXPECT_ERR(read(fd, buf, 1), EBADF);
    EXPECT(close(fd) == 0);

    fd = open(FP("t_ex"), O_RDONLY | O_APPEND); /* O_APPEND must not grant write access */
    EXPECT(fd >= 0);
    EXPECT_ERR(write(fd, "x", 1), EBADF);
    EXPECT(close(fd) == 0);

    /* path normalisation: "//." + ROOT + name */
    char odd[64];
    snprintf(odd, sizeof odd, "//.%s%s", ROOT, "t_ex");
    fd = open(odd, O_RDONLY);
    EXPECT(fd >= 0);
    EXPECT(close(fd) == 0);

    /* bad descriptors, double close */
    EXPECT_ERR(close(9999), EBADF);
    EXPECT_ERR(close(-1), EBADF);
    EXPECT_ERR(read(9999, buf, 1), EBADF);
    EXPECT_ERR(write(-1, "x", 1), EBADF);
    fd = open(FP("t_ex"), O_RDONLY);
    EXPECT(fd >= 0);
    EXPECT(close(fd) == 0);
    EXPECT_ERR(close(fd), EBADF);
    return T_PASS;
}

static int t_file_roundtrip(void)
{
    for (size_t i = 0; i < sizeof wbuf; i++)
        wbuf[i] = pat(i);

    int fd = open(FP("t_rw"), O_CREAT | O_EXCL | O_WRONLY, 0644);
    EXPECT(fd >= 0);
    EXPECT(write_all(fd, wbuf, sizeof wbuf) == 0); /* spans 5 user pages */
    EXPECT(close(fd) == 0);

    /* read back with awkward chunk sizes */
    fd = open(FP("t_rw"), O_RDONLY);
    EXPECT(fd >= 0);
    static const size_t sizes[] = { 1, 7, 100, 4095, 4096, 4097, 1000, 3333 };
    size_t got = 0, k = 0;
    memset(rbuf, 0, sizeof rbuf);
    while (got < sizeof rbuf) {
        size_t want = sizes[k++ % (sizeof sizes / sizeof sizes[0])];
        if (want > sizeof rbuf - got)
            want = sizeof rbuf - got;
        ssize_t n = read(fd, rbuf + got, want);
        EXPECT(n == (ssize_t)want);
        got += (size_t)n;
    }
    EXPECT(read(fd, rbuf, 16) == 0); /* EOF */
    EXPECT(memcmp(wbuf, rbuf, sizeof wbuf) == 0);
    EXPECT(close(fd) == 0);

    /* one big read */
    fd = open(FP("t_rw"), O_RDONLY);
    EXPECT(fd >= 0);
    memset(rbuf, 0, sizeof rbuf);
    EXPECT(read(fd, rbuf, 30000 > sizeof rbuf ? sizeof rbuf : 30000) == (ssize_t)sizeof rbuf);
    EXPECT(memcmp(wbuf, rbuf, sizeof wbuf) == 0);
    EXPECT(close(fd) == 0);
    return T_PASS;
}

static int t_trunc_append(void)
{
    char buf[64];
    int fd = open(FP("t_ta"), O_CREAT | O_WRONLY | O_TRUNC, 0644);
    EXPECT(fd >= 0);
    EXPECT(write(fd, "abc", 3) == 3);
    EXPECT(close(fd) == 0);

    fd = open(FP("t_ta"), O_WRONLY | O_APPEND);
    EXPECT(fd >= 0);
    EXPECT(write(fd, "def", 3) == 3);
    EXPECT(write(fd, "ghi", 3) == 3);
    EXPECT(close(fd) == 0);

    fd = open(FP("t_ta"), O_RDONLY);
    EXPECT(fd >= 0);
    EXPECT(read(fd, buf, sizeof buf) == 9);
    EXPECT(memcmp(buf, "abcdefghi", 9) == 0);
    EXPECT(close(fd) == 0);

    fd = open(FP("t_ta"), O_WRONLY | O_TRUNC);
    EXPECT(fd >= 0);
    EXPECT(close(fd) == 0);
    fd = open(FP("t_ta"), O_RDONLY);
    EXPECT(fd >= 0);
    EXPECT(read(fd, buf, sizeof buf) == 0);
    EXPECT(close(fd) == 0);
    return T_PASS;
}

static int t_console(void)
{
    int fd = open(CONSOLE, O_RDWR);
    EXPECT(fd >= 0);

    static const char msg[] = "    [console write ok]\n";
    EXPECT(write(fd, msg, sizeof msg - 1) == (ssize_t)(sizeof msg - 1));
    EXPECT(write(fd, "", 0) == 0);

    memset(wbuf, '.', 600); /* bigger than the driver's 256-byte chunks */
    wbuf[599] = '\n';
    EXPECT(write(fd, wbuf, 600) == 600);

    struct iovec iov[3] = {
        { (void *)"    [wv:", 8 }, { (void *)"abc", 3 }, { (void *)"]\n", 2 },
    };
    EXPECT(writev(fd, iov, 3) == 13);
    EXPECT(writev(fd, iov, 0) == 0);
    EXPECT_ERR(writev(fd, (struct iovec *)1, 2), EFAULT);

    char buf[16];
    EXPECT(read(fd, buf, sizeof buf) == 0); /* no input yet: EOF */
    EXPECT(close(fd) == 0);
    return T_PASS;
}

/* the console is not a tty yet: update this test when you add termios */
static int t_ioctl(void)
{
    int fd = open(CONSOLE, O_RDWR);
    EXPECT(fd >= 0);
    errno = 0;
    EXPECT(isatty(fd) == 0);
    EXPECT(errno == ENOTTY);
    EXPECT(close(fd) == 0);
    return T_PASS;
}

static int t_fd_table(void)
{
    int fds[512]; /* the user stack is small: keep locals modest */
    int n = 0;
    while (n < 512) {
        int fd = open(CONSOLE, O_WRONLY);
        if (fd < 0) {
            EXPECT(errno == EMFILE); /* the per-process limit must report EMFILE */
            break;
        }
        fds[n++] = fd;
    }
    EXPECT(n > 20);
    for (int i = 0; i < n; i++)
        EXPECT(close(fds[i]) == 0);

    /* the lowest free fd is always handed out */
    int a = open(CONSOLE, O_WRONLY);
    int b = open(CONSOLE, O_WRONLY);
    int c = open(CONSOLE, O_WRONLY);
    EXPECT(a >= 0 && b == a + 1 && c == b + 1);
    EXPECT(close(b) == 0);
    int d = open(CONSOLE, O_WRONLY);
    EXPECT(d == b);
    EXPECT(close(a) == 0 && close(c) == 0 && close(d) == 0);
    return T_PASS;
}

/* ---------------------------------------------- 3. user pointers (EFAULT) */

static int t_bad_pointers(void)
{
    /* a regular file: unlike /dev/null it really has to read the buffer */
    int fd = open(FP("t_bp0"), O_CREAT | O_WRONLY | O_TRUNC, 0644);
    EXPECT(fd >= 0);

    EXPECT_ERR(write(fd, (void *)1, 4), EFAULT);
    EXPECT_ERR(write(fd, (void *)0x10000000UL, 4), EFAULT);          /* user range, unmapped */
    EXPECT_ERR(write(fd, (void *)0x0000800000000000UL, 4), EFAULT);  /* first non-canonical */
    EXPECT_ERR(write(fd, (void *)0xFFFF800000001000UL, 4), EFAULT);  /* kernel half */
    EXPECT_ERR(write(fd, (void *)(0x0000800000000000UL - 2), 4), EFAULT); /* crosses the end */
    EXPECT_ERR(open((char *)1, O_RDONLY), EFAULT);
    EXPECT_ERR(open((char *)0x10000000UL, O_RDONLY), EFAULT);
    EXPECT_ERR(execve((char *)1, NULL, NULL), EFAULT);
    EXPECT(close(fd) == 0);

    /* read() must not write into read-only user memory (the code) */
    EXPECT(make_file(FP("t_bp"), "hello", 0644) == 0);
    fd = open(FP("t_bp"), O_RDONLY);
    EXPECT(fd >= 0);
    EXPECT_ERR(read(fd, (void *)1, 5), EFAULT);
    EXPECT_ERR(read(fd, (void *)t_bad_pointers, 5), EFAULT);
    EXPECT(close(fd) == 0);
    return T_PASS;
}

/* Linux: a read() that fails with EFAULT does not consume the data */
static int t_read_no_consume(void)
{
    char buf[8];
    EXPECT(make_file(FP("t_nc"), "hello", 0644) == 0);
    int fd = open(FP("t_nc"), O_RDONLY);
    EXPECT(fd >= 0);
    EXPECT_ERR(read(fd, (void *)1, 5), EFAULT);
    ssize_t n = read(fd, buf, sizeof buf);
    if (n != 5)
        FAILF("after a failed read the next read returned %ld (want 5): "
              "the offset was advanced although nothing reached user space", (long)n);
    EXPECT(memcmp(buf, "hello", 5) == 0);
    EXPECT(close(fd) == 0);
    return T_PASS;
}

/* ------------------------------------------------------- 4. fork / wait */

static int t_fork_basic(void)
{
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0)
        _exit(42);
    EXPECT(reap(p) == 42);

    static const int codes[] = { 0, 1, 2, 127, 128, 255 };
    for (size_t i = 0; i < sizeof codes / sizeof codes[0]; i++) {
        p = fork();
        EXPECT(p >= 0);
        if (p == 0)
            _exit(codes[i]);
        int got = reap(p);
        if (got != codes[i])
            FAILF("child exited with %d, reaped %d", codes[i], got);
    }

    p = fork();
    EXPECT(p >= 0);
    if (p == 0)
        _exit(300); /* only the low 8 bits count */
    EXPECT(reap(p) == (300 & 0xff));
    return T_PASS;
}

static int t_wait_errors(void)
{
    EXPECT_ERR(wait(NULL), ECHILD);
    EXPECT_ERR(waitpid(-1, NULL, 0), ECHILD);
    EXPECT_ERR(waitpid(-1, NULL, WNOHANG), ECHILD);
    EXPECT_ERR(waitpid(99999, NULL, 0), ECHILD);

    /* a NULL status pointer is legal and must not lose the child */
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0)
        _exit(3);
    EXPECT(waitpid(p, NULL, 0) == p);
    EXPECT_ERR(waitpid(p, NULL, 0), ECHILD); /* a child is reaped once */

    /* wait() hands out each child exactly once */
    pid_t kids[3];
    for (int i = 0; i < 3; i++) {
        kids[i] = fork();
        if (kids[i] == 0)
            _exit(10 + i);
        EXPECT(kids[i] > 0);
    }
    int seen = 0;
    for (int i = 0; i < 3; i++) {
        int st = 0;
        pid_t r = wait(&st);
        EXPECT(r > 0 && WIFEXITED(st));
        int idx = -1;
        for (int j = 0; j < 3; j++)
            if (kids[j] == r)
                idx = j;
        EXPECT(idx >= 0);
        EXPECT(WEXITSTATUS(st) == 10 + idx);
        seen |= 1 << idx;
    }
    EXPECT(seen == 7);
    EXPECT_ERR(wait(NULL), ECHILD);
    return T_PASS;
}

static int t_wnohang(void)
{
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) /* cannot exit before the parent creates the flag */
        _exit(wait_for_file(FP("t_flag1")) == 0 ? 7 : 99);

    int st = 0;
    pid_t r = waitpid(p, &st, WNOHANG);
    if (r != 0)
        FAILF("WNOHANG on a running child returned %d (want 0)", (int)r);

    EXPECT(make_file(FP("t_flag1"), "go", 0644) == 0);
    int code = reap(p);
    if (code != 7)
        FAILF("child exit code %d (99 = never saw the flag)", code);
    return T_PASS;
}

static int t_fork_isolation(void)
{
    int local = 7;
    g_data = 5;
    g_bss = 6;
    for (size_t i = 0; i < sizeof g_big; i++)
        g_big[i] = pat(i);

    /* three children in a row: each must see the PARENT's values, not a
     * previous child's writes (catches a shared or reused address space) */
    for (int i = 0; i < 3; i++) {
        pid_t p = fork();
        EXPECT(p >= 0);
        if (p == 0) {
            if (g_data != 5 || g_bss != 6 || local != 7)
                _exit(1);
            if (g_big[12345] != pat(12345) || g_big[29999] != pat(29999))
                _exit(2);
            g_data = 100 + i;
            g_bss = 200 + i;
            local = 300 + i;
            g_big[12345] = 0xEE;
            if (g_data != 100 + i)
                _exit(3);
            _exit(0);
        }
        int code = reap(p);
        if (code != 0)
            FAILF("child %d failed check #%d (1 scalars, 2 big array, 3 own write)", i, code);
        if (g_data != 5 || g_bss != 6 || local != 7 || g_big[12345] != pat(12345))
            FAILF("child %d modified the parent's memory", i);
    }

    /* the parent's later writes must not reach an already running child */
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        if (wait_for_file(FP("t_flag2")) != 0)
            _exit(2);
        _exit(g_data == 5 ? 0 : 1);
    }
    g_data = 999;
    EXPECT(make_file(FP("t_flag2"), "go", 0644) == 0);
    int code = reap(p);
    g_data = 5;
    if (code != 0)
        FAILF("child saw the parent's write after fork (code %d)", code);
    return T_PASS;
}

static int t_fork_fds(void)
{
    char buf[32];

    /* an open file description is shared: so is its offset */
    int fd = open(FP("t_off"), O_CREAT | O_RDWR | O_TRUNC, 0644);
    EXPECT(fd >= 0);
    EXPECT(write(fd, "AAAA", 4) == 4);
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0)
        _exit(write(fd, "BB", 2) == 2 ? 0 : 1);
    EXPECT(reap(p) == 0);
    EXPECT(write(fd, "CC", 2) == 2);
    EXPECT(close(fd) == 0);

    fd = open(FP("t_off"), O_RDONLY);
    EXPECT(fd >= 0);
    ssize_t n = read(fd, buf, sizeof buf);
    if (n != 8 || memcmp(buf, "AAAABBCC", 8) != 0)
        FAILF("file holds %ld bytes, want \"AAAABBCC\": the offset is not shared across fork", (long)n);
    EXPECT(close(fd) == 0);

    /* each process has its own table: the child closing its copy keeps ours open */
    fd = open(FP("t_off"), O_WRONLY | O_APPEND);
    EXPECT(fd >= 0);
    p = fork();
    EXPECT(p >= 0);
    if (p == 0)
        _exit(close(fd) == 0 ? 0 : 1);
    EXPECT(reap(p) == 0);
    EXPECT(write(fd, "!", 1) == 1);
    EXPECT(close(fd) == 0);

    /* ...and a new fd opened in the child gets the same number as in the parent */
    p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        int f = open(FP("t_off"), O_RDONLY);
        _exit(f < 0 ? 255 : f);
    }
    int pf = open(FP("t_off"), O_RDONLY);
    EXPECT(pf >= 0);
    int cf = reap(p);
    EXPECT(close(pf) == 0);
    if (cf != pf)
        FAILF("child's first free fd is %d, parent's is %d", cf, pf);
    return T_PASS;
}

/* adoption by init only makes sense when this program IS pid 1 */
static int t_orphans(void)
{
    errno = 0;
    long me = syscall(SYS_getpid);
    if (me < 0 && errno == ENOSYS) {
        say("    getpid is not implemented\n");
        return T_SKIP;
    }
    if (me != 1) {
        say("    not pid 1 (pid %ld)\n", me);
        return T_SKIP;
    }

    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        pid_t g = fork();
        if (g == 0)
            _exit(wait_for_file(FP("t_flag3")) == 0 ? 33 : 99);
        _exit(g > 0 ? 0 : 1); /* dies first: the grandchild is orphaned */
    }
    EXPECT(reap(p) == 0);
    EXPECT(make_file(FP("t_flag3"), "go", 0644) == 0);

    int st = 0;
    pid_t r = waitpid(-1, &st, 0); /* the adopted orphan is now OUR child */
    EXPECT(r > 0 && r != p);
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 33)
        FAILF("orphan status 0x%x (want exit code 33)", st);
    return T_PASS;
}

/* ------------------------------------------------------------------ pipes */

static int pipe_basic_body(void)
{
    int fds[2];
    char buf[32];

    EXPECT(pipe(fds) == 0);
    EXPECT(fds[0] >= 3 && fds[1] > fds[0]); /* the two lowest free fds */
    EXPECT(write(fds[1], "hello world", 11) == 11);
    EXPECT(read(fds[0], buf, 4) == 4 && memcmp(buf, "hell", 4) == 0);
    EXPECT(read(fds[0], buf, 32) == 7 && memcmp(buf, "o world", 7) == 0);
    EXPECT(write(fds[1], "", 0) == 0);  /* zero-length: must return at once... */
    EXPECT(read(fds[0], buf, 0) == 0);  /* ...even on an empty pipe */

    EXPECT(write(fds[1], "x", 1) == 1);
    EXPECT(close(fds[1]) == 0);
    EXPECT(read(fds[0], buf, 32) == 1); /* data written before the close is still there */
    EXPECT(read(fds[0], buf, 32) == 0); /* then EOF, repeatedly */
    EXPECT(read(fds[0], buf, 32) == 0);
    EXPECT(close(fds[0]) == 0);
    return T_PASS;
}

static int pipe_errors_body(void)
{
    int fds[2];
    char buf[8];

    EXPECT(pipe(fds) == 0);
    EXPECT_ERR(read(fds[1], buf, 1), EBADF);  /* the write end is not readable */
    EXPECT_ERR(write(fds[0], "x", 1), EBADF); /* the read end is not writable */
    EXPECT(close(fds[0]) == 0 && close(fds[1]) == 0);

    /* a failed pipe() must not leak descriptors */
    int a = open(CONSOLE, O_WRONLY);
    EXPECT(a >= 0);
    EXPECT(close(a) == 0);
    int *volatile bad = (int *)1, *volatile null = NULL;
    EXPECT_ERR(pipe(bad), EFAULT);
    EXPECT_ERR(pipe(null), EFAULT);
    int b = open(CONSOLE, O_WRONLY);
    EXPECT(b == a);
    EXPECT(close(b) == 0);

    /* EPIPE once every read end is closed (ignore SIGPIPE so Linux does not kill us) */
    signal(SIGPIPE, SIG_IGN);
    EXPECT(pipe(fds) == 0);
    EXPECT(close(fds[0]) == 0);
    EXPECT_ERR(write(fds[1], "x", 1), EPIPE);
    EXPECT(close(fds[1]) == 0);
    return T_PASS;
}

#define BIG_TOTAL 200000 /* far more than the pipe can hold: the writer must block */

static int pipe_transfer_body(void)
{
    int fds[2];
    EXPECT(pipe(fds) == 0);
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        close(fds[0]);
        unsigned char chunk[1000];
        size_t sent = 0;
        while (sent < BIG_TOTAL) {
            size_t n = BIG_TOTAL - sent < sizeof chunk ? BIG_TOTAL - sent : sizeof chunk;
            for (size_t i = 0; i < n; i++)
                chunk[i] = pat(sent + i);
            if (write_all(fds[1], chunk, n) != 0)
                _exit(1);
            sent += n;
        }
        _exit(0);
    }

    EXPECT(close(fds[1]) == 0); /* keep ONLY the read end, or EOF never comes */
    unsigned char buf[777];     /* odd size on purpose */
    size_t got = 0;
    for (;;) {
        ssize_t n = read(fds[0], buf, sizeof buf);
        EXPECT(n >= 0);
        if (n == 0)
            break;
        for (ssize_t i = 0; i < n; i++)
            if (buf[i] != pat(got + (size_t)i))
                FAILF("byte %zu corrupted", got + (size_t)i);
        got += (size_t)n;
    }
    EXPECT(got == BIG_TOTAL);
    EXPECT(close(fds[0]) == 0);
    EXPECT(reap(p) == 0);
    return T_PASS;
}

#define REC  100  /* well under PIPE_BUF (4096): each write() must stay in one piece */
#define RECS 4000

static int pipe_atomic_body(void)
{
    int fds[2];
    EXPECT(pipe(fds) == 0);
    pid_t kids[2];
    for (int k = 0; k < 2; k++) {
        kids[k] = fork();
        EXPECT(kids[k] >= 0);
        if (kids[k] == 0) {
            close(fds[0]);
            unsigned char rec[REC];
            memset(rec, 'A' + k, REC);
            for (int i = 0; i < RECS; i++)
                if (write_all(fds[1], rec, REC) != 0)
                    _exit(1);
            _exit(0);
        }
    }
    EXPECT(close(fds[1]) == 0);

    unsigned char rec[REC];
    int count = 0, seen[2] = { 0, 0 };
    for (;;) {
        size_t got = 0;
        while (got < REC) { /* never read across a record boundary */
            ssize_t n = read(fds[0], rec + got, REC - got);
            EXPECT(n >= 0);
            if (n == 0)
                break;
            got += (size_t)n;
        }
        if (got == 0)
            break;
        EXPECT(got == REC);
        for (int i = 1; i < REC; i++)
            if (rec[i] != rec[0])
                FAILF("record %d is interleaved: a %d-byte write() was split", count, REC);
        EXPECT(rec[0] == 'A' || rec[0] == 'B');
        seen[rec[0] - 'A']++;
        count++;
    }
    EXPECT(count == 2 * RECS && seen[0] == RECS && seen[1] == RECS);
    EXPECT(close(fds[0]) == 0);
    EXPECT(reap(kids[0]) == 0 && reap(kids[1]) == 0);
    return T_PASS;
}

/* A process's descriptors must be closed when it EXITS, not when the parent
 * calls wait(): shell pipelines depend on it. If this test is reported as
 * blocked, the exit path does not release the fd table. */
static int pipe_exit_body(void)
{
    int fds[2];
    char c;
    EXPECT(pipe(fds) == 0);
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        close(fds[0]);
        if (write(fds[1], "x", 1) != 1)
            _exit(1);
        _exit(wait_for_file(FP("t_flag4")) == 0 ? 0 : 2);
    }
    EXPECT(close(fds[1]) == 0);
    EXPECT(read(fds[0], &c, 1) == 1 && c == 'x');
    EXPECT(make_file(FP("t_flag4"), "go", 0644) == 0);
    EXPECT(read(fds[0], &c, 1) == 0); /* EOF, although we have NOT waited for the child */
    EXPECT(close(fds[0]) == 0);
    EXPECT(reap(p) == 0);
    return T_PASS;
}

static int pipe2_flags_body(void)
{
    int fds[2];
    EXPECT_ERR(pipe2(fds, O_APPEND), EINVAL); /* not a valid pipe2 flag */
    EXPECT(pipe2(fds, O_CLOEXEC) == 0);
    EXPECT(close(fds[0]) == 0 && close(fds[1]) == 0);
    return T_PASS;
}

static int t_pipe_basic(void)    { return guarded(pipe_basic_body); }
static int t_pipe_errors(void)   { return guarded(pipe_errors_body); }
static int t_pipe_transfer(void) { return guarded(pipe_transfer_body); }
static int t_pipe_atomic(void)   { return guarded(pipe_atomic_body); }
static int t_pipe_exit(void)     { return guarded(pipe_exit_body); }
static int t_pipe2_flags(void)   { return guarded(pipe2_flags_body); }

/* -------------------------------------------------------------- 5. execve */

static int exec_child(int argc, char **argv)
{
    if (argc != 7)
        return 50;
    if (strcmp(argv[2], "hello") != 0)
        return 51;
    const char *foo = getenv("FOO"), *empty = getenv("EMPTY");
    if (!foo || strcmp(foo, "bar") != 0 || !empty || *empty)
        return 52;
    if (getauxval(AT_PAGESZ) != 4096 || !getauxval(AT_RANDOM))
        return 53;
    int keep = atoi(argv[3]), cl = atoi(argv[4]);
    errno = 0;
    if (close(cl) != -1 || errno != EBADF) /* O_CLOEXEC must have closed it */
        return 54;
    int p0 = atoi(argv[5]), p1 = atoi(argv[6]);
    if (p0 >= 0) { /* pipe2(O_CLOEXEC) descriptors must be gone as well */
        errno = 0;
        if (close(p0) != -1 || errno != EBADF)
            return 58;
        errno = 0;
        if (close(p1) != -1 || errno != EBADF)
            return 58;
    }
    if (g_data != 1) /* a fresh image: .data is back to its initial value */
        return 56;
    if (write(keep, "    [exec ok]\n", 14) != 14)
        return 57;
    return 55;
}

static int t_execve(void)
{
    g_data = 77;
    int keep = open(CONSOLE, O_WRONLY);
    int cl = open(CONSOLE, O_WRONLY | O_CLOEXEC);
    EXPECT(keep >= 0 && cl >= 0);

    int pp[2] = { -1, -1 };
    if (pipe2(pp, O_CLOEXEC) != 0)
        pp[0] = pp[1] = -1; /* pipe2 missing: the child skips this check */
    char a_keep[16], a_cl[16], a_p0[16], a_p1[16];
    snprintf(a_keep, sizeof a_keep, "%d", keep);
    snprintf(a_cl, sizeof a_cl, "%d", cl);
    snprintf(a_p0, sizeof a_p0, "%d", pp[0]);
    snprintf(a_p1, sizeof a_p1, "%d", pp[1]);
    char *args[] = { self_path, "--exec-child", "hello", a_keep, a_cl, a_p0, a_p1, NULL };
    char *envs[] = { "FOO=bar", "EMPTY=", NULL };

    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        execve(self_path, args, envs);
        _exit(120);
    }
    int code = reap(p);
    close(keep);
    close(cl);
    if (code != 55)
        FAILF("exec'd child exited with %d (50 argc, 51 argv, 52 env, 53 auxv, "
              "54 cloexec, 56 .data not fresh, 57 kept fd, 58 pipe2 cloexec, 120 execve failed)", code);
    return T_PASS;
}

static int t_exec_fail(void)
{
    EXPECT(make_file(FP("t_text"), "just text, not an ELF\n", 0755) == 0);
    EXPECT(make_file(FP("t_stub"), "\x7f" "ELF", 0755) == 0);

    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) { /* every failed execve must RETURN and leave us alive */
        char *argv0[] = { "x", NULL };
        char *env0[] = { NULL };
        errno = 0;
        if (execve("/definitely/missing", argv0, env0) != -1 || errno != ENOENT) _exit(1);
        errno = 0;
        if (execve("/", argv0, env0) != -1 || errno != EACCES) _exit(2);
        errno = 0;
        if (execve(FP("t_text"), argv0, env0) != -1 || errno != ENOEXEC) _exit(3);
        errno = 0;
        if (execve(FP("t_stub"), argv0, env0) != -1 || errno != ENOEXEC) _exit(4);
        errno = 0;
        if (execve((char *)1, argv0, env0) != -1 || errno != EFAULT) _exit(5);
        _exit(0);
    }
    int code = reap(p);
    if (code != 0)
        FAILF("failed-exec check #%d (1 missing, 2 directory, 3 text, 4 truncated ELF, 5 bad pointer)", code);
    return T_PASS;
}

/* ------------------------------------------------------------------ signals */

static void delay(void) /* user-mode busy wait: several timer ticks, whatever the syscall speed */
{
    for (volatile long i = 0; i < 30000000L; i++)
        ;
}

static void child_spin(void) /* runs user code for a while, then exits with 99 */
{
    for (volatile long i = 0; i < 300000000L; i++)
        ;
    _exit(99);
}

static int syscall_missing(long nr)
{
    errno = 0;
    syscall(nr, 0x7fffffffL, 0L, 0L, 0L, 0L, 0L);
    return errno == ENOSYS;
}

static int died_of(int st, int sig)
{
    return WIFSIGNALED(st) && WTERMSIG(st) == sig;
}

/* every signal whose default action is "terminate" (or core) must kill a running child */
static int kill_expect_signal(int sig)
{
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0)
        child_spin();
    EXPECT(kill(p, sig) == 0);
    int st = 0;
    EXPECT(waitpid(p, &st, 0) == p);
    if (!died_of(st, sig))
        FAILF("signal %d: wait status 0x%x (%s)", sig, st,
              WIFEXITED(st) ? "the child exited normally instead" : "not killed by that signal");
    return T_PASS;
}

static int t_kill_default(void)
{
    if (syscall_missing(SYS_kill)) {
        say("    kill is not implemented\n");
        return T_SKIP;
    }
    static const int sigs[] = { SIGHUP, SIGINT, SIGUSR1, SIGUSR2, SIGPIPE, SIGALRM, SIGTERM,
                                SIGKILL, SIGQUIT, SIGABRT, SIGSEGV, SIGFPE, SIGILL };
    for (size_t i = 0; i < sizeof sigs / sizeof sigs[0]; i++) {
        int r = kill_expect_signal(sigs[i]);
        if (r != T_PASS)
            return r;
    }
    return T_PASS;
}

/* signals ignored by default must not disturb the child */
static int t_kill_ignored(void)
{
    if (syscall_missing(SYS_kill)) {
        say("    kill is not implemented\n");
        return T_SKIP;
    }
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0)
        _exit(wait_for_file(FP("t_sigflag1")) == 0 ? 7 : 99);
    EXPECT(kill(p, SIGURG) == 0);
    EXPECT(kill(p, SIGWINCH) == 0);
    EXPECT(kill(p, SIGCHLD) == 0);
    EXPECT(kill(p, SIGCONT) == 0); /* continuing a process that is not stopped does nothing */
    delay();
    int st = 0;
    pid_t r = waitpid(p, &st, WNOHANG);
    if (r != 0)
        FAILF("the child died (waitpid=%d, status 0x%x) of an ignored signal", (int)r, st);
    EXPECT(make_file(FP("t_sigflag1"), "go", 0644) == 0);
    EXPECT(reap(p) == 7);
    return T_PASS;
}

static int t_kill_errors(void)
{
    if (syscall_missing(SYS_kill)) {
        say("    kill is not implemented\n");
        return T_SKIP;
    }
    EXPECT_ERR(kill(0x7ffffff0, SIGTERM), ESRCH);
    EXPECT_ERR(kill(0x7ffffff0, 0), ESRCH);

    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0)
        _exit(wait_for_file(FP("t_sigflag2")) == 0 ? 7 : 99);
    EXPECT(kill(p, 0) == 0); /* signal 0: existence check, nothing is delivered */
    EXPECT_ERR(kill(p, 1000), EINVAL);
    delay();
    EXPECT(make_file(FP("t_sigflag2"), "go", 0644) == 0);
    EXPECT(reap(p) == 7); /* the null signal must not have disturbed it */

    if (!syscall_missing(SYS_getpid))
        EXPECT(kill(getpid(), 0) == 0);
    return T_PASS;
}

static int sigmask_body(void)
{
    sigset_t set, old, cur;

    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    sigaddset(&set, SIGUSR2);
    EXPECT(sigprocmask(SIG_BLOCK, &set, &old) == 0);
    EXPECT(sigprocmask(SIG_BLOCK, NULL, &cur) == 0); /* set == NULL: only read the mask */
    EXPECT(sigismember(&cur, SIGUSR1) == 1 && sigismember(&cur, SIGUSR2) == 1);
    EXPECT(sigismember(&cur, SIGTERM) == 0 && sigismember(&cur, SIGINT) == 0);

    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    EXPECT(sigprocmask(SIG_UNBLOCK, &set, NULL) == 0);
    EXPECT(sigprocmask(SIG_BLOCK, NULL, &cur) == 0);
    EXPECT(sigismember(&cur, SIGUSR1) == 0 && sigismember(&cur, SIGUSR2) == 1);

    sigemptyset(&set);
    sigaddset(&set, SIGTERM);
    EXPECT(sigprocmask(SIG_SETMASK, &set, &old) == 0);
    EXPECT(sigismember(&old, SIGUSR2) == 1 && sigismember(&old, SIGUSR1) == 0); /* oldset = the previous mask */
    EXPECT(sigprocmask(SIG_BLOCK, NULL, &cur) == 0);
    EXPECT(sigismember(&cur, SIGTERM) == 1 && sigismember(&cur, SIGUSR2) == 0);

    /* bit n-1 <-> signal n: SIGHUP is signal 1, SIGSYS is signal 31 */
    sigemptyset(&set);
    sigaddset(&set, SIGHUP);
    sigaddset(&set, SIGSYS);
    EXPECT(sigprocmask(SIG_SETMASK, &set, NULL) == 0);
    EXPECT(sigprocmask(SIG_BLOCK, NULL, &cur) == 0);
    EXPECT(sigismember(&cur, SIGHUP) == 1 && sigismember(&cur, SIGSYS) == 1);
    EXPECT(sigismember(&cur, SIGINT) == 0 && sigismember(&cur, SIGUSR1) == 0);

    /* SIGKILL and SIGSTOP can never be blocked */
    sigfillset(&set);
    EXPECT(sigprocmask(SIG_SETMASK, &set, NULL) == 0);
    EXPECT(sigprocmask(SIG_BLOCK, NULL, &cur) == 0);
    EXPECT(sigismember(&cur, SIGKILL) == 0 && sigismember(&cur, SIGSTOP) == 0);
    EXPECT(sigismember(&cur, SIGTERM) == 1 && sigismember(&cur, SIGUSR1) == 1);

    /* the mask is inherited by fork */
    sigemptyset(&set);
    sigaddset(&set, SIGUSR2);
    EXPECT(sigprocmask(SIG_SETMASK, &set, NULL) == 0);
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        sigset_t m;
        if (sigprocmask(SIG_BLOCK, NULL, &m) != 0)
            _exit(1);
        _exit(sigismember(&m, SIGUSR2) == 1 && sigismember(&m, SIGUSR1) == 0 ? 0 : 2);
    }
    EXPECT(reap(p) == 0);

    /* raw syscall errors */
    EXPECT_ERR(syscall(SYS_rt_sigprocmask, 99, &set, NULL, 8), EINVAL);        /* bad "how" */
    EXPECT_ERR(syscall(SYS_rt_sigprocmask, SIG_BLOCK, &set, NULL, 4), EINVAL); /* wrong sigset size */
    EXPECT_ERR(syscall(SYS_rt_sigprocmask, SIG_BLOCK, (void *)1, NULL, 8), EFAULT);
    EXPECT_ERR(syscall(SYS_rt_sigprocmask, SIG_BLOCK, NULL, (void *)1, 8), EFAULT);
    return T_PASS;
}

static int t_sigmask(void)
{
    if (syscall_missing(SYS_rt_sigprocmask)) {
        say("    rt_sigprocmask is not implemented\n");
        return T_SKIP;
    }
    return guarded(sigmask_body); /* in a child: do not leave a blocked mask behind */
}

/* a blocked signal stays pending, and is delivered the moment it is unblocked */
static int blocked_pending_body(void)
{
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        sigset_t s;
        sigemptyset(&s);
        sigaddset(&s, SIGTERM);
        if (sigprocmask(SIG_BLOCK, &s, NULL) != 0)
            _exit(1);
        if (make_file(FP("t_sigready"), "r", 0644) != 0)
            _exit(2);
        if (wait_for_file(FP("t_sigunblock")) != 0)
            _exit(3);
        sigprocmask(SIG_UNBLOCK, &s, NULL); /* the pending SIGTERM is delivered right here */
        _exit(55);                          /* reaching this line means the signal was lost */
    }
    EXPECT(wait_for_file(FP("t_sigready")) == 0);
    EXPECT(kill(p, SIGTERM) == 0);
    delay();
    int st = 0;
    pid_t r = waitpid(p, &st, WNOHANG);
    if (r != 0)
        FAILF("the child died (waitpid=%d, status 0x%x) although SIGTERM is blocked", (int)r, st);
    EXPECT(make_file(FP("t_sigunblock"), "go", 0644) == 0);
    EXPECT(waitpid(p, &st, 0) == p);
    if (!died_of(st, SIGTERM))
        FAILF("after unblocking: status 0x%x (exit code 55 = the pending signal was lost)", st);
    return T_PASS;
}

static int t_blocked_pending(void)
{
    if (syscall_missing(SYS_kill) || syscall_missing(SYS_rt_sigprocmask)) {
        say("    kill or rt_sigprocmask is not implemented\n");
        return T_SKIP;
    }
    return guarded(blocked_pending_body);
}

/* ---- SIGSTOP / SIGCONT: progress is measured by the size of a file the child appends to */

static long count_bytes(const char *path)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    long total = 0;
    char buf[1024];
    for (;;) {
        ssize_t n = read(fd, buf, sizeof buf);
        if (n <= 0)
            break;
        total += n;
    }
    close(fd);
    return total;
}

static int wait_progress(const char *path, long at_least)
{
    for (int i = 0; i < 3000; i++) {
        if (count_bytes(path) >= at_least)
            return 0;
        for (volatile long j = 0; j < 1000000L; j++)
            ;
    }
    return -1;
}

static int stop_cont_body(void)
{
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        int fd = open(FP("t_sigprog"), O_CREAT | O_WRONLY | O_APPEND, 0644);
        if (fd < 0)
            _exit(1);
        for (long i = 0; i < 300000; i++) {
            if (write(fd, "x", 1) != 1)
                _exit(2);
            for (volatile int k = 0; k < 200; k++) /* slow the child down a little */
                __asm__ volatile("pause");
        }
        _exit(99);
    }
    EXPECT(wait_progress(FP("t_sigprog"), 50) == 0);

    EXPECT(kill(p, SIGSTOP) == 0);
    delay(); /* the stop takes effect at the child's next return to user mode */
    long c1 = count_bytes(FP("t_sigprog"));
    delay();
    long c2 = count_bytes(FP("t_sigprog"));
    if (c1 < 50 || c2 != c1)
        FAILF("the child kept running while stopped: %ld -> %ld bytes", c1, c2);

    EXPECT(kill(p, SIGCONT) == 0);
    if (wait_progress(FP("t_sigprog"), c1 + 50) != 0)
        FAILF("the child never resumed after SIGCONT (still %ld bytes)", count_bytes(FP("t_sigprog")));

    EXPECT(kill(p, SIGKILL) == 0);
    int st = 0;
    EXPECT(waitpid(p, &st, 0) == p);
    if (!died_of(st, SIGKILL))
        FAILF("final status 0x%x, want death by SIGKILL", st);
    return T_PASS;
}

static int t_stop_cont(void)
{
    if (syscall_missing(SYS_kill)) {
        say("    kill is not implemented\n");
        return T_SKIP;
    }
    return guarded(stop_cont_body);
}

/* SIGKILL must work on a stopped process: its threads sleep in the stop queue */
static int kill_stopped_body(void)
{
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0)
        child_spin();
    EXPECT(kill(p, SIGSTOP) == 0);
    delay();
    EXPECT(kill(p, SIGKILL) == 0);
    int st = 0;
    EXPECT(waitpid(p, &st, 0) == p);
    if (!died_of(st, SIGKILL))
        FAILF("status 0x%x, want death by SIGKILL", st);
    return T_PASS;
}

static int t_kill_stopped(void)
{
    if (syscall_missing(SYS_kill)) {
        say("    kill is not implemented\n");
        return T_SKIP;
    }
    return guarded(kill_stopped_body);
}

/* a process blocked in the kernel (read on an empty pipe) must still be killable:
 * needs sleeps that a signal can interrupt */
static int kill_reader_body(void)
{
    static const int sigs[] = { SIGKILL, SIGTERM };
    for (size_t i = 0; i < 2; i++) {
        int fds[2];
        EXPECT(pipe(fds) == 0);
        pid_t p = fork();
        EXPECT(p >= 0);
        if (p == 0) {
            char c;
            (void)!read(fds[0], &c, 1); /* both ends stay open: it blocks */
            _exit(1);
        }
        delay();
        EXPECT(kill(p, sigs[i]) == 0);
        int st = 0;
        EXPECT(waitpid(p, &st, 0) == p);
        if (!died_of(st, sigs[i]))
            FAILF("signal %d: status 0x%x, the blocked reader was not killed", sigs[i], st);
        close(fds[0]);
        close(fds[1]);
    }
    return T_PASS;
}

static int t_kill_reader(void)
{
    if (syscall_missing(SYS_kill)) {
        say("    kill is not implemented\n");
        return T_SKIP;
    }
    return guarded(kill_reader_body);
}

/* The classic lost wake-up: the signal lands anywhere between "the child enters the
 * kernel" and "the child is asleep". Sweep the delay from 0 up to long after the
 * child blocked; every single child must die. A 'blocked' report here means a
 * signal sent just before the sleep was never noticed. */
static int kill_race_body(void)
{
    for (int i = 0; i < 150; i++) {
        int fds[2];
        int sig = (i & 1) ? SIGTERM : SIGKILL;
        guard_progress();
        if (i % 25 == 0)
            say("    round %d/150\n", i); /* a frozen counter = a real hang, a moving one = just slow */
        EXPECT(pipe(fds) == 0);
        pid_t p = fork();
        EXPECT(p >= 0);
        if (p == 0) {
            char c;
            (void)!read(fds[0], &c, 1); /* both ends stay open: it blocks */
            _exit(1);
        }
        for (volatile long d = 0; d < (long)i * i * 8; d++)
            ;
        EXPECT(kill(p, sig) == 0);
        int st = 0;
        EXPECT(waitpid(p, &st, 0) == p);
        if (!died_of(st, sig))
            FAILF("round %d (signal %d): status 0x%x, the reader survived", i, sig, st);
        close(fds[0]);
        close(fds[1]);
    }
    return T_PASS;
}

static int t_kill_race(void)
{
    if (syscall_missing(SYS_kill)) {
        say("    kill is not implemented\n");
        return T_SKIP;
    }
    return guarded(kill_race_body);
}

/* signals ignored by default must not interrupt a blocked read(): no EINTR */
static int ignored_no_eintr_body(void)
{
    int fds[2];
    EXPECT(pipe(fds) == 0);
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        close(fds[1]);
        char c;
        errno = 0;
        ssize_t n = read(fds[0], &c, 1); /* must wait for the data */
        _exit(n == 1 && c == 'k' ? 0 : (n < 0 && errno == EINTR ? 2 : 1));
    }
    EXPECT(close(fds[0]) == 0);
    delay();
    EXPECT(kill(p, SIGURG) == 0);
    EXPECT(kill(p, SIGWINCH) == 0);
    EXPECT(kill(p, SIGCHLD) == 0);
    delay();
    EXPECT(write(fds[1], "k", 1) == 1);
    int code = reap(p);
    if (code == 2)
        FAILF("read() returned EINTR because of a signal whose action is 'ignore'");
    EXPECT(code == 0);
    EXPECT(close(fds[1]) == 0);
    return T_PASS;
}

static int t_ignored_no_eintr(void)
{
    if (syscall_missing(SYS_kill)) {
        say("    kill is not implemented\n");
        return T_SKIP;
    }
    return guarded(ignored_no_eintr_body);
}

/* ------------------------------------------------------------ signal handlers */

static int fp_ok(int k, long n); /* defined with the CPU-state tests */

static volatile sig_atomic_t g_got, g_signo, g_info_signo, g_m1, g_m2;
static volatile int g_flag, g_hits;
static const char *g_ack_path;

static void h_count(int sig) { (void)sig; g_got++; }

static void h_basic(int sig, siginfo_t *info, void *uc)
{
    (void)uc;
    g_got++;
    g_signo = sig;
    g_info_signo = info ? info->si_signo : -1;
    sigset_t cur;
    sigprocmask(SIG_BLOCK, NULL, &cur);
    g_m1 = sigismember(&cur, SIGUSR1);
    g_m2 = sigismember(&cur, SIGUSR2);
}

static void h_nodefer(int sig)
{
    g_got++;
    sigset_t cur;
    sigprocmask(SIG_BLOCK, NULL, &cur);
    g_m1 = sigismember(&cur, sig);
}

static void h_hit(int sig) { (void)sig; if (++g_hits >= 20) g_flag = 1; }

static void h_fp(int sig) /* clobbers the SSE registers on purpose */
{
    (void)sig;
    volatile double a = 1.5;
    for (int i = 0; i < 200; i++)
        a = a * 1.0001 + 0.25;
}

static void h_ack(int sig) /* async-signal-safe: tells the parent "I ran" */
{
    (void)sig;
    g_hits++;
    int fd = open(g_ack_path, O_CREAT | O_WRONLY, 0644);
    if (fd >= 0)
        close(fd);
}

/* A leaf function written in assembly: fills every general register and three
 * slots of the red zone (below rsp) with patterns, spins until *flag != 0, then
 * checks that nothing changed. A signal handler may interrupt it anywhere. */
int sig_asm_spin(volatile int *flag);
__asm__(
    ".text\n"
    ".globl sig_asm_spin\n"
    ".type sig_asm_spin, @function\n"
    "sig_asm_spin:\n"
    "    push %rbx\n    push %rbp\n    push %r12\n    push %r13\n    push %r14\n    push %r15\n"
    "    movabs $0x1111111111111111, %rax\n    mov %rax, -8(%rsp)\n"
    "    movabs $0x2222222222222222, %rax\n    mov %rax, -64(%rsp)\n"
    "    movabs $0x3333333333333333, %rax\n    mov %rax, -128(%rsp)\n"
    "    movabs $0xB1B1B1B1B1B1B1B1, %rbx\n"
    "    movabs $0xB2B2B2B2B2B2B2B2, %rbp\n"
    "    movabs $0xC1C1C1C1C1C1C1C1, %r12\n"
    "    movabs $0xC2C2C2C2C2C2C2C2, %r13\n"
    "    movabs $0xC3C3C3C3C3C3C3C3, %r14\n"
    "    movabs $0xC4C4C4C4C4C4C4C4, %r15\n"
    "    movabs $0xD1D1D1D1D1D1D1D1, %rsi\n"
    "    movabs $0xD2D2D2D2D2D2D2D2, %rdx\n"
    "    movabs $0xD3D3D3D3D3D3D3D3, %rcx\n"
    "    movabs $0xE1E1E1E1E1E1E1E1, %r8\n"
    "    movabs $0xE2E2E2E2E2E2E2E2, %r9\n"
    "    movabs $0xE3E3E3E3E3E3E3E3, %r10\n"
    "    movabs $0xE4E4E4E4E4E4E4E4, %r11\n"
    "1:  cmpl $0, (%rdi)\n"
    "    je 1b\n"
    "    movabs $0xB1B1B1B1B1B1B1B1, %rax\n    cmp %rax, %rbx\n    jne 9f\n"
    "    movabs $0xB2B2B2B2B2B2B2B2, %rax\n    cmp %rax, %rbp\n    jne 9f\n"
    "    movabs $0xC1C1C1C1C1C1C1C1, %rax\n    cmp %rax, %r12\n    jne 9f\n"
    "    movabs $0xC2C2C2C2C2C2C2C2, %rax\n    cmp %rax, %r13\n    jne 9f\n"
    "    movabs $0xC3C3C3C3C3C3C3C3, %rax\n    cmp %rax, %r14\n    jne 9f\n"
    "    movabs $0xC4C4C4C4C4C4C4C4, %rax\n    cmp %rax, %r15\n    jne 9f\n"
    "    movabs $0xD1D1D1D1D1D1D1D1, %rax\n    cmp %rax, %rsi\n    jne 9f\n"
    "    movabs $0xD2D2D2D2D2D2D2D2, %rax\n    cmp %rax, %rdx\n    jne 9f\n"
    "    movabs $0xD3D3D3D3D3D3D3D3, %rax\n    cmp %rax, %rcx\n    jne 9f\n"
    "    movabs $0xE1E1E1E1E1E1E1E1, %rax\n    cmp %rax, %r8\n    jne 9f\n"
    "    movabs $0xE2E2E2E2E2E2E2E2, %rax\n    cmp %rax, %r9\n    jne 9f\n"
    "    movabs $0xE3E3E3E3E3E3E3E3, %rax\n    cmp %rax, %r10\n    jne 9f\n"
    "    movabs $0xE4E4E4E4E4E4E4E4, %rax\n    cmp %rax, %r11\n    jne 9f\n"
    "    movabs $0x1111111111111111, %rax\n    cmp %rax, -8(%rsp)\n    jne 9f\n"
    "    movabs $0x2222222222222222, %rax\n    cmp %rax, -64(%rsp)\n    jne 9f\n"
    "    movabs $0x3333333333333333, %rax\n    cmp %rax, -128(%rsp)\n    jne 9f\n"
    "    xor %eax, %eax\n"
    "    jmp 8f\n"
    "9:  mov $1, %eax\n"
    "8:  pop %r15\n    pop %r14\n    pop %r13\n    pop %r12\n    pop %rbp\n    pop %rbx\n    ret\n"
    ".size sig_asm_spin, .-sig_asm_spin\n"
    ".pushsection .note.GNU-stack,\"\",@progbits\n.popsection\n"
);

#define HANDLER_SKIP_CHECK()                                                        \
    do {                                                                            \
        if (syscall_missing(SYS_rt_sigaction) || syscall_missing(SYS_kill) ||       \
            syscall_missing(SYS_getpid) || syscall_missing(SYS_rt_sigprocmask)) {   \
            say("    rt_sigaction/kill/getpid/rt_sigprocmask not all implemented\n"); \
            return T_SKIP;                                                          \
        }                                                                           \
    } while (0)

struct ksa { void *handler; unsigned long flags; void *restorer; unsigned long mask; };

static int sigaction_errors_body(void)
{
    struct sigaction sa, old;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = h_count;
    EXPECT_ERR(sigaction(SIGKILL, &sa, NULL), EINVAL);
    EXPECT_ERR(sigaction(SIGSTOP, &sa, NULL), EINVAL);
    EXPECT(sigaction(SIGKILL, NULL, &old) == 0); /* querying them is allowed */

    struct ksa k;
    memset(&k, 0, sizeof k);
    EXPECT_ERR(syscall(SYS_rt_sigaction, SIGUSR1, &k, NULL, 4), EINVAL);     /* wrong sigset size */
    EXPECT_ERR(syscall(SYS_rt_sigaction, SIGUSR1, (void *)1, NULL, 8), EFAULT);
    EXPECT_ERR(syscall(SYS_rt_sigaction, SIGUSR1, NULL, (void *)1, 8), EFAULT);
    EXPECT_ERR(syscall(SYS_rt_sigaction, 0, &k, NULL, 8), EINVAL);
    EXPECT_ERR(syscall(SYS_rt_sigaction, 65, &k, NULL, 8), EINVAL);
    return T_PASS;
}

static int t_sigaction_errors(void)
{
    HANDLER_SKIP_CHECK();
    return guarded(sigaction_errors_body);
}

static int sig_self_body(void)
{
    struct sigaction sa, old;
    sigset_t cur, one, two;
    pid_t me = getpid();

    /* 1. delivery before kill() returns; arguments; mask inside and after the handler */
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = h_basic;
    sa.sa_flags = SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    sigaddset(&sa.sa_mask, SIGUSR2);
    EXPECT(sigaction(SIGUSR1, &sa, NULL) == 0);
    EXPECT(kill(me, SIGUSR1) == 0);
    EXPECT(g_got == 1);
    EXPECT(g_signo == SIGUSR1 && g_info_signo == SIGUSR1);
    EXPECT(g_m1 == 1 && g_m2 == 1); /* blocked inside the handler: the signal itself + sa_mask */
    EXPECT(sigprocmask(SIG_BLOCK, NULL, &cur) == 0);
    EXPECT(sigismember(&cur, SIGUSR1) == 0 && sigismember(&cur, SIGUSR2) == 0); /* restored by sigreturn */
    EXPECT(sigaction(SIGUSR1, NULL, &old) == 0);
    EXPECT(old.sa_sigaction == h_basic && (old.sa_flags & SA_SIGINFO));
    EXPECT(sigismember(&old.sa_mask, SIGUSR2) == 1); /* sa_mask comes back in the user's bit order */

    /* 2. SA_NODEFER: the signal is not blocked inside its own handler */
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = h_nodefer;
    sa.sa_flags = SA_NODEFER;
    sigemptyset(&sa.sa_mask);
    g_got = 0;
    g_m1 = 99;
    EXPECT(sigaction(SIGUSR2, &sa, NULL) == 0);
    EXPECT(kill(me, SIGUSR2) == 0);
    EXPECT(g_got == 1 && g_m1 == 0);

    /* 3. SA_RESETHAND: a one-shot handler */
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = h_count;
    sa.sa_flags = SA_RESETHAND;
    sigemptyset(&sa.sa_mask);
    g_got = 0;
    EXPECT(sigaction(SIGUSR1, &sa, NULL) == 0);
    EXPECT(kill(me, SIGUSR1) == 0);
    EXPECT(g_got == 1);
    EXPECT(sigaction(SIGUSR1, NULL, &old) == 0);
    EXPECT(old.sa_handler == SIG_DFL);

    /* 4. SIG_IGN: nothing happens */
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = SIG_IGN;
    sigemptyset(&sa.sa_mask);
    EXPECT(sigaction(SIGUSR2, &sa, NULL) == 0);
    g_got = 0;
    EXPECT(kill(me, SIGUSR2) == 0);
    EXPECT(g_got == 0);

    /* 5. blocked -> pending -> delivered the moment it is unblocked */
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = h_count;
    sigemptyset(&sa.sa_mask);
    EXPECT(sigaction(SIGUSR1, &sa, NULL) == 0);
    EXPECT(sigaction(SIGUSR2, &sa, NULL) == 0);
    sigemptyset(&one);
    sigaddset(&one, SIGUSR1);
    EXPECT(sigprocmask(SIG_BLOCK, &one, NULL) == 0);
    g_got = 0;
    EXPECT(kill(me, SIGUSR1) == 0);
    EXPECT(g_got == 0);
    EXPECT(sigprocmask(SIG_UNBLOCK, &one, NULL) == 0);
    EXPECT(g_got == 1); /* delivered before sigprocmask() returned */

    /* 6. two different pending signals: both are delivered */
    sigemptyset(&two);
    sigaddset(&two, SIGUSR1);
    sigaddset(&two, SIGUSR2);
    EXPECT(sigprocmask(SIG_BLOCK, &two, NULL) == 0);
    g_got = 0;
    EXPECT(kill(me, SIGUSR1) == 0);
    EXPECT(kill(me, SIGUSR2) == 0);
    EXPECT(g_got == 0);
    EXPECT(sigprocmask(SIG_UNBLOCK, &two, NULL) == 0);
    EXPECT(g_got == 2);
    return T_PASS;
}

static int t_sig_self(void)
{
    HANDLER_SKIP_CHECK();
    return guarded(sig_self_body);
}

/* handlers interrupt a leaf function at random points: every register and the red zone must survive */
static int sig_async_body(void)
{
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_handler = h_hit;
        sigemptyset(&sa.sa_mask);
        if (sigaction(SIGUSR1, &sa, NULL) != 0)
            _exit(10);
        if (make_file(FP("t_sigasm_ready"), "r", 0644) != 0)
            _exit(11);
        _exit(sig_asm_spin(&g_flag)); /* 0 = intact, 1 = something was corrupted */
    }
    EXPECT(wait_for_file(FP("t_sigasm_ready")) == 0);
    int st = 0;
    pid_t r = 0;
    for (int i = 0; i < 400 && r == 0; i++) {
        guard_progress();
        EXPECT(kill(p, SIGUSR1) == 0);
        delay();
        r = waitpid(p, &st, WNOHANG);
    }
    if (r != p) {
        kill(p, SIGKILL);
        waitpid(p, &st, 0);
        FAILF("the handler never ran 20 times");
    }
    if (!WIFEXITED(st))
        FAILF("the child was killed (status 0x%x): the signal frame or sigreturn is broken", st);
    if (WEXITSTATUS(st) != 0)
        FAILF("a register or the red zone changed across a handler (child exit %d)", WEXITSTATUS(st));
    return T_PASS;
}

static int t_sig_async(void)
{
    HANDLER_SKIP_CHECK();
    return guarded(sig_async_body);
}

/* the handler clobbers the SSE registers while the child computes in doubles */
static int sig_fp_body(void)
{
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_handler = h_fp;
        sigemptyset(&sa.sa_mask);
        if (sigaction(SIGUSR1, &sa, NULL) != 0)
            _exit(10);
        if (make_file(FP("t_sigfp_ready"), "r", 0644) != 0)
            _exit(11);
        _exit(fp_ok(3, 40000000L) ? 0 : 200);
    }
    EXPECT(wait_for_file(FP("t_sigfp_ready")) == 0);
    int st = 0;
    pid_t r = 0;
    for (int i = 0; i < 3000 && r == 0; i++) {
        if (i % 16 == 0)
            guard_progress();
        EXPECT(kill(p, SIGUSR1) == 0);
        for (volatile long d = 0; d < 3000000L; d++)
            ;
        r = waitpid(p, &st, WNOHANG);
    }
    if (r != p) {
        kill(p, SIGKILL);
        waitpid(p, &st, 0);
        FAILF("the child never finished its floating-point loop");
    }
    if (!WIFEXITED(st))
        FAILF("the child was killed (status 0x%x)", st);
    if (WEXITSTATUS(st) == 200)
        FAILF("SSE state corrupted by a handler: the live registers must be saved and restored by the signal frame");
    EXPECT(WEXITSTATUS(st) == 0);
    return T_PASS;
}

static int t_sig_fp(void)
{
    HANDLER_SKIP_CHECK();
    return guarded(sig_fp_body);
}

/* SA_RESTART: a blocked read() is restarted after the handler; without it, EINTR */
static int restart_case(int flags, int want_eintr, const char *ready, const char *ack)
{
    int fds[2];
    EXPECT(pipe(fds) == 0);
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_handler = h_ack;
        sa.sa_flags = flags;
        sigemptyset(&sa.sa_mask);
        g_ack_path = ack;
        if (sigaction(SIGUSR1, &sa, NULL) != 0)
            _exit(10);
        close(fds[1]);
        if (make_file(ready, "r", 0644) != 0)
            _exit(11);
        char c = 0;
        errno = 0;
        ssize_t n = read(fds[0], &c, 1);
        int e = errno;
        if (g_hits != 1)
            _exit(12);
        if (n == 1 && c == 'k')
            _exit(want_eintr ? 13 : 0);
        if (n < 0 && e == EINTR)
            _exit(want_eintr ? 0 : 14);
        _exit(15);
    }
    EXPECT(close(fds[0]) == 0);
    EXPECT(wait_for_file(ready) == 0);
    delay(); /* the child is now blocked in read() */
    EXPECT(kill(p, SIGUSR1) == 0);
    EXPECT(wait_for_file(ack) == 0); /* the handler has run */
    if (!want_eintr)
        EXPECT(write(fds[1], "k", 1) == 1);
    int code = reap(p);
    if (code != 0)
        FAILF("child exit %d (12 handler count, 13 read restarted without SA_RESTART, "
              "14 EINTR although SA_RESTART, 15 other)", code);
    EXPECT(close(fds[1]) == 0);
    return T_PASS;
}

static int sig_restart_body(void)
{
    int r = restart_case(SA_RESTART, 0, FP("t_rs_ready1"), FP("t_rs_ack1"));
    if (r != T_PASS)
        return r;
    return restart_case(0, 1, FP("t_rs_ready2"), FP("t_rs_ack2"));
}

static int t_sig_restart(void)
{
    HANDLER_SKIP_CHECK();
    return guarded(sig_restart_body);
}

/* a stop + continue must be invisible to a blocked read(): no EINTR */
static int sig_stopcont_body(void)
{
    int fds[2];
    EXPECT(pipe(fds) == 0);
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        close(fds[1]);
        if (make_file(FP("t_sc_ready"), "r", 0644) != 0)
            _exit(11);
        char c = 0;
        errno = 0;
        ssize_t n = read(fds[0], &c, 1);
        if (n == 1 && c == 'k')
            _exit(0);
        _exit(n < 0 && errno == EINTR ? 14 : 15);
    }
    EXPECT(close(fds[0]) == 0);
    EXPECT(wait_for_file(FP("t_sc_ready")) == 0);
    delay();
    EXPECT(kill(p, SIGSTOP) == 0);
    delay();
    EXPECT(kill(p, SIGCONT) == 0);
    delay();
    EXPECT(write(fds[1], "k", 1) == 1);
    int code = reap(p);
    if (code != 0)
        FAILF("child exit %d (14 = read() returned EINTR because of SIGSTOP/SIGCONT)", code);
    EXPECT(close(fds[1]) == 0);
    return T_PASS;
}

static int t_sig_stopcont(void)
{
    HANDLER_SKIP_CHECK();
    return guarded(sig_stopcont_body);
}

/* fork keeps handlers and mask; execve resets handlers (ignored ones stay ignored), keeps the mask */
static int exec_sig(void)
{
    struct sigaction o1, o2;
    sigset_t m;
    if (sigaction(SIGUSR1, NULL, &o1) != 0 || sigaction(SIGUSR2, NULL, &o2) != 0)
        return 64;
    sigprocmask(SIG_BLOCK, NULL, &m);
    if (o1.sa_handler != SIG_DFL)
        return 61;
    if (o2.sa_handler != SIG_IGN)
        return 62;
    if (sigismember(&m, SIGTERM) != 1)
        return 63;
    return 60;
}

static int sig_inherit_body(void)
{
    struct sigaction sa;
    sigset_t m;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = h_count;
    sigemptyset(&sa.sa_mask);
    EXPECT(sigaction(SIGUSR1, &sa, NULL) == 0);
    sa.sa_handler = SIG_IGN;
    EXPECT(sigaction(SIGUSR2, &sa, NULL) == 0);
    sigemptyset(&m);
    sigaddset(&m, SIGTERM);
    EXPECT(sigprocmask(SIG_BLOCK, &m, NULL) == 0);

    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) { /* the handler was inherited */
        g_got = 0;
        if (kill(getpid(), SIGUSR1) != 0)
            _exit(2);
        _exit(g_got == 1 ? 0 : 1);
    }
    int code = reap(p);
    if (code != 0)
        FAILF("after fork the handler did not run in the child (exit %d)", code);

    p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        char *args[] = { self_path, "--exec-sig", NULL };
        char *envs[] = { NULL };
        execve(self_path, args, envs);
        _exit(120);
    }
    code = reap(p);
    if (code != 60)
        FAILF("after execve: exit %d (61 handler not reset, 62 SIG_IGN lost, 63 mask lost, 120 execve failed)", code);
    return T_PASS;
}

static int t_sig_inherit(void)
{
    HANDLER_SKIP_CHECK();
    return guarded(sig_inherit_body);
}

#ifdef TEST_KERNEL_SIGNALS
/* Signals generated BY THE KERNEL. Build with -DTEST_KERNEL_SIGNALS once page
 * faults / exceptions / SIGPIPE raise signals: until then a user-mode fault
 * panics the kernel, which is why this group is opt-in. */
static void do_segv_null(void)   { *(volatile int *)0 = 1; }
static void do_segv_kernel(void) { (void)*(volatile int *)0xFFFF800000001000UL; }
static void do_ill(void)         { __asm__ volatile("ud2"); }
static void do_fpe(void) /* a real div: the compiler would fold "1 / z" into a comparison */
{
    __asm__ volatile("xor %%edx, %%edx\n\tmov $1, %%eax\n\txor %%ecx, %%ecx\n\tdiv %%ecx"
                     ::: "eax", "ecx", "edx", "cc");
}
static void do_hlt(void)         { __asm__ volatile("hlt"); } /* privileged: #GP in ring 3 */
static void do_stray_sigreturn(void) { syscall(SYS_rt_sigreturn); } /* no signal frame exists */
static void do_sigpipe(void)
{
    int f[2];
    signal(SIGPIPE, SIG_DFL);
    if (pipe(f))
        _exit(97);
    close(f[0]);
    (void)!write(f[1], "x", 1);
    _exit(98); /* surviving the write means no SIGPIPE */
}

static int fault_expect(const char *what, void (*fault)(void), int sig)
{
    pid_t p = fork();
    EXPECT(p >= 0);
    if (p == 0) {
        fault();
        _exit(99);
    }
    int st = 0;
    EXPECT(waitpid(p, &st, 0) == p);
    if (!died_of(st, sig))
        FAILF("%s: wait status 0x%x, want death by signal %d", what, st, sig);
    return T_PASS;
}

static int t_fault_signals(void)
{
    int r;
    if ((r = fault_expect("write to NULL", do_segv_null, SIGSEGV)) != T_PASS) return r;
    if ((r = fault_expect("read of a kernel address", do_segv_kernel, SIGSEGV)) != T_PASS) return r;
    if ((r = fault_expect("hlt in ring 3", do_hlt, SIGSEGV)) != T_PASS) return r;
    if ((r = fault_expect("ud2", do_ill, SIGILL)) != T_PASS) return r;
    if ((r = fault_expect("division by zero", do_fpe, SIGFPE)) != T_PASS) return r;
    if ((r = fault_expect("rt_sigreturn without a frame", do_stray_sigreturn, SIGSEGV)) != T_PASS) return r;
    return fault_expect("write to a pipe without readers", do_sigpipe, SIGPIPE);
}
#endif

/* -------------------------------------- 6. CPU state across context switches */

static uint64_t mix(uint64_t seed, long n)
{
    uint64_t a = seed, b = seed ^ 0x9E3779B97F4A7C15ull, c = ~seed, d = seed * 3 + 1;
    for (long i = 0; i < n; i++) {
        a += b ^ (c >> 3);
        b = (b << 7) | (b >> 57);
        b += d;
        c ^= a * 0x2545F4914F6CDD1Dull;
        d += (uint64_t)i;
        __asm__ volatile("" : "+r"(a), "+r"(b), "+r"(c), "+r"(d));
    }
    return a ^ b ^ c ^ d;
}

static int fp_ok(int k, long n)
{
    double acc = 0.0;
    for (long i = 0; i < n; i++) {
        acc += (double)i * 0.5 + (double)k; /* every partial sum is exact */
        __asm__ volatile("" : "+x"(acc));
    }
    double want = 0.25 * (double)n * (double)(n - 1) + (double)k * (double)n;
    return acc == want;
}

#define KIDS   6
#define ITERS  20000000L

/* long computations in several processes at once: with preemption the CPU
 * switches between them, and every register (integer and SSE) must survive */
static int t_cpu_state(void)
{
    pid_t kids[KIDS];
    for (int k = 0; k < KIDS; k++) {
        kids[k] = fork();
        if (kids[k] == 0) {
            if (!fp_ok(k, ITERS))
                _exit(200);
            _exit((int)(mix((uint64_t)k + 1, ITERS) & 0x7f));
        }
        EXPECT(kids[k] > 0);
    }
    for (int k = 0; k < KIDS; k++) {
        int want = (int)(mix((uint64_t)k + 1, ITERS) & 0x7f); /* the parent works too */
        int got = reap(kids[k]);
        if (got == 200)
            FAILF("child %d: SSE state corrupted (is it saved per thread at context switch?)", k);
        if (got != want)
            FAILF("child %d: integer result 0x%x, want 0x%x", k, got, want);
    }
    return T_PASS;
}

/* ------------------------------------------------------------------ main */

struct test {
    const char *name;
    int (*fn)(void);
};

static const struct test tests[] = {
    { "stack_and_auxv",    t_stack_auxv },
    { "bss_is_zero",       t_bss_zero },
    { "syscall_inventory", t_inventory },
    { "open_errors",       t_open_errors },
    { "file_roundtrip",    t_file_roundtrip },
    { "trunc_and_append",  t_trunc_append },
    { "console_write",     t_console },
    { "ioctl_notty",       t_ioctl },
    { "fd_table",          t_fd_table },
    { "bad_pointers",      t_bad_pointers },
    { "read_no_consume",   t_read_no_consume },
    { "fork_basic",        t_fork_basic },
    { "wait_errors",       t_wait_errors },
    { "wait_wnohang",      t_wnohang },
    { "fork_isolation",    t_fork_isolation },
    { "fork_fd_sharing",   t_fork_fds },
    { "orphan_adoption",   t_orphans },
    { "pipe_basic",        t_pipe_basic },
    { "pipe_errors",       t_pipe_errors },
    { "pipe_big_transfer", t_pipe_transfer },
    { "pipe_write_atomic", t_pipe_atomic },
    { "pipe_exit_closes",  t_pipe_exit },
    { "pipe2_flags",       t_pipe2_flags },
    { "execve",            t_execve },
    { "execve_failures",   t_exec_fail },
    { "kill_default",      t_kill_default },
    { "kill_ignored",      t_kill_ignored },
    { "kill_errors",       t_kill_errors },
    { "sigprocmask",       t_sigmask },
    { "blocked_pending",   t_blocked_pending },
    { "sigstop_sigcont",   t_stop_cont },
    { "kill_stopped",      t_kill_stopped },
    { "kill_blocked_read", t_kill_reader },
    { "kill_read_race",    t_kill_race },
    { "ignored_no_eintr",  t_ignored_no_eintr },
    { "sigaction_errors",  t_sigaction_errors },
    { "handler_self",      t_sig_self },
    { "handler_async_regs", t_sig_async },
    { "handler_fp_state",  t_sig_fp },
    { "handler_restart",   t_sig_restart },
    { "stop_cont_restart", t_sig_stopcont },
    { "handler_inherit",   t_sig_inherit },
#ifdef TEST_KERNEL_SIGNALS
    { "kernel_signals",    t_fault_signals },
#endif
    { "cpu_state_preempt", t_cpu_state },
};

int main(int argc, char **argv)
{
    self_path = argv[0];
    g_argc = argc;
    g_argv = argv;

    if (argc >= 2 && strcmp(argv[1], "--exec-child") == 0)
        return exec_child(argc, argv);
    if (argc >= 2 && strcmp(argv[1], "--exec-sig") == 0)
        return exec_sig();

#ifdef HOST_TEST
    struct rlimit nocore = { 0, 0 };
    setrlimit(RLIMIT_CORE, &nocore); /* the signal tests kill children with SIGSEGV etc. */
#endif
#ifndef HOST_TEST
    /* the kernel does not open stdio for init yet */
    if (write(1, "", 0) < 0 && errno == EBADF) {
        open(CONSOLE, O_RDONLY);
        open(CONSOLE, O_WRONLY);
        open(CONSOLE, O_WRONLY);
    }
#endif

    int once = argc >= 2 && strcmp(argv[1], "--once") == 0;
    int pass = 0, fail = 0, skip = 0;
    size_t n = sizeof tests / sizeof tests[0];
    say("\n=== userspace test suite: %zu tests ===\n", n);

    for (size_t i = 0; i < n; i++) {
        say("[RUN ] %s\n", tests[i].name);
        errno = 0;
        int r = tests[i].fn();
        if (r == T_PASS) {
            say("[PASS] %s\n", tests[i].name);
            pass++;
        } else if (r == T_SKIP) {
            say("[SKIP] %s\n", tests[i].name);
            skip++;
        } else {
            say("[FAIL] %s\n", tests[i].name);
            fail++;
        }
    }

    say("=== %d passed, %d failed, %d skipped ===\n", pass, fail, skip);
    if (!fail)
        say("ALL TESTS PASSED\n");

#ifdef HOST_TEST
    (void)once;
    return fail ? 1 : 0;
#else
    if (once) /* started by init.c: report through the exit code */
        return fail ? 1 : 0;
    for (;;) /* running as pid 1 itself: never exit */
        __builtin_ia32_pause();
#endif
}