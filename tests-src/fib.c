/*
 * fib.c -- integer arithmetic / loop test (arm64-apple-macosx).
 *
 * Prints fib(0)..fib(20) one per line, then fib(30) and fib(60).
 * fib(60) = 1548008755920 exceeds 32 bits, so a translator/emulator that
 * truncates additions or immediates to 32 bits fails here. The program
 * also self-checks fib(20)/fib(30)/fib(60) and prints a PASS/FAIL line
 * with a matching exit status (0 = PASS, 1 = FAIL).
 *
 * Same rules as hello.c: no stdio/printf (own decimal conversion),
 * only write/exit; works linked against libSystem or -nostdlib
 * (with -DTL_NOSTDLIB, raw syscalls and a stack-reading _start).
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

/* Unsigned 64-bit decimal conversion, no printf. */
static void tl_write_ull(unsigned long long v)
{
    char tmp[20];
    int n = 0;
    int i;

    if (v == 0) {
        tl_write_str("0");
        return;
    }
    while (v > 0) {
        tmp[n++] = (char)('0' + (int)(v % 10ULL));
        v /= 10ULL;
    }
    for (i = n - 1; i >= 0; i--)
        tl_write_all(1, &tmp[i], 1);
}

/* Signed 64-bit decimal conversion (argc values etc. stay small). */
static void tl_write_long(long long v)
{
    if (v < 0) {
        tl_write_str("-");
        tl_write_ull(0ULL - (unsigned long long)v);
    } else {
        tl_write_ull((unsigned long long)v);
    }
}

/* Iterative, unsigned 64-bit; fib(60) needs no wider arithmetic. */
static unsigned long long tl_fib(int n)
{
    unsigned long long a = 0;
    unsigned long long b = 1;
    int i;

    for (i = 0; i < n; i++) {
        unsigned long long next = a + b;
        a = b;
        b = next;
    }
    return a;
}

static int tl_main(int argc, char **argv)
{
    int n;
    int ok = 1;

    (void)argc;
    (void)argv;

    for (n = 0; n <= 20; n++) {
        tl_write_str("fib(");
        tl_write_long(n);
        tl_write_str(")=");
        tl_write_ull(tl_fib(n));
        tl_write_str("\n");
    }

    tl_write_str("fib(30)=");
    tl_write_ull(tl_fib(30));
    tl_write_str("\n");

    tl_write_str("fib(60)=");
    tl_write_ull(tl_fib(60));
    tl_write_str("\n");

    if (tl_fib(20) != 6765ULL || tl_fib(30) != 832040ULL ||
        tl_fib(60) != 1548008755920ULL)
        ok = 0;

    tl_write_str(ok ? "fib: PASS\n" : "fib: FAIL\n");
    return ok ? 0 : 1;
}

#if defined(TL_NOSTDLIB)
__attribute__((used)) void _start(void)
{
    long *sp;
    __asm__ volatile("mov %0, sp" : "=r"(sp));
    tl_exit(tl_main((int)sp[0], (char **)(sp + 1)));
}
#else
int main(int argc, char **argv)
{
    return tl_main(argc, argv);
}
#endif
