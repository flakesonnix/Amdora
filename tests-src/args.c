/*
 * args.c -- argc/argv plumbing test (arm64-apple-macosx).
 *
 * Prints exactly:
 *     argc=<argc>
 *     argv[0]=<argv[0]>
 *     argv[1]=<argv[1]>
 *     ...
 * one per line, and nothing else. Exit 0 normally; exit 1 only if the
 * guest receives argc < 1, a NULL argv array, or a NULL argv[i] for
 * i < argc (such entries are printed as "(null)").
 *
 * This is the test that pins down tl-run's process-entry contract:
 * in libSystem mode crt1 must forward the loader-supplied argc/argv to
 * main(); in -nostdlib mode _start must find argc at (%sp) and the
 * argv pointer array immediately above it (argc, argv[0..argc], NULL),
 * which is the layout dyld/macOS uses and the layout tl-run must
 * synthesize when it loads the Mach-O itself.
 *
 * No stdio/printf; only write/exit (raw syscalls under -DTL_NOSTDLIB).
 */

#if defined(TL_NOSTDLIB)

static long tl_syscall3(long num, long a0, long a1, long a2)
{
    register long x0 __asm__("x0") = a0;
    register long x1 __asm__("x1") = a1;
    register long x2 __asm__("x2") = a2;
    register long x16 __asm__("x16") = num;
    __asm__ volatile("svc #0x80"
                     : "+r"(x0)
                     : "r"(x1), "r"(x2), "r"(x16)
                     : "memory");
    return x0;
}

static long tl_write(int fd, const void *buf, unsigned long len)
{
    return tl_syscall3(0x2000004L, fd, (long)buf, (long)len);
}

static void tl_exit(int code)
{
    tl_syscall3(0x2000001L, code, 0, 0);
    __builtin_unreachable();
}

#else

extern long write(int fd, const void *buf, unsigned long len);
extern void exit(int code) __attribute__((noreturn));

static long tl_write(int fd, const void *buf, unsigned long len)
{
    return write(fd, buf, len);
}

__attribute__((unused)) static void tl_exit(int code)
{
    exit(code);
}

#endif

static void tl_write_all(int fd, const char *buf, unsigned long len)
{
    while (len > 0) {
        long n = tl_write(fd, buf, len);
        if (n <= 0)
            return;
        buf += n;
        len -= (unsigned long)n;
    }
}

static void tl_write_str(const char *s)
{
    unsigned long len = 0;
    while (s[len] != '\0')
        len++;
    tl_write_all(1, s, len);
}

static void tl_write_long(long long v)
{
    char tmp[20];
    int n = 0;
    int i;
    unsigned long long mag;

    if (v < 0) {
        tl_write_str("-");
        mag = 0ULL - (unsigned long long)v;
    } else {
        mag = (unsigned long long)v;
    }
    if (mag == 0) {
        tl_write_str("0");
        return;
    }
    while (mag > 0) {
        tmp[n++] = (char)('0' + (int)(mag % 10ULL));
        mag /= 10ULL;
    }
    for (i = n - 1; i >= 0; i--)
        tl_write_all(1, &tmp[i], 1);
}

__attribute__((used)) static int tl_main(int argc, char **argv)
{
    int i;
    int rc = 0;

    tl_write_str("argc=");
    tl_write_long(argc);
    tl_write_str("\n");

    if (argc < 1 || argv == (char **)0)
        return 1;

    for (i = 0; i < argc; i++) {
        tl_write_str("argv[");
        tl_write_long(i);
        tl_write_str("]=");
        if (argv[i] == (char *)0) {
            tl_write_str("(null)");
            rc = 1;
        } else {
            tl_write_str(argv[i]);
        }
        tl_write_str("\n");
    }
    return rc;
}

#if defined(TL_NOSTDLIB)
/* Naked entry: a plain C prologue would allocate its frame before the
 * "mov sp" asm runs, so sp[0] would read below the real stack top.
 * dyld layout at _start: sp -> argc, argv[0..], NULL, ... */
__attribute__((used, naked)) void _start(void)
{
    __asm__ volatile("add x1, sp, #8\n"
                     "ldr x0, [sp]\n"
                     "b _tl_main\n");
}
#else
int main(int argc, char **argv)
{
    return tl_main(argc, argv);
}
#endif
