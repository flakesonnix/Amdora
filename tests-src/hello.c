/*
 * hello.c -- minimal TranslationLayer smoke test (arm64-apple-macosx).
 *
 * Writes one line to stdout and exits 0. Deliberately uses no stdio and
 * no printf: only write(2) and exit(2), declared by hand below, plus a
 * hand-rolled string writer. That keeps the binary's import surface to
 * exactly what tl-run's libSystem shim / raw-syscall path must provide.
 *
 * Entry modes (output and exit status are identical in both):
 *   - Default (linked against libSystem): ordinary main().
 *   - -DTL_NOSTDLIB (linked -nostdlib): _start reads argc/argv from the
 *     initial stack (sp: argc, argv[0..argc], NULL, ...) and issues raw
 *     macOS arm64 syscalls (svc #0x80, syscall number in x16:
 *     exit = 0x2000001, write = 0x2000004).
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

#else /* linked against libSystem */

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

/* Write all bytes, tolerating short writes; stop silently on error. */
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

static int tl_main(int argc, char **argv)
{
    (void)argc;
    (void)argv;
    tl_write_str("Hello from arm64!\n");
    return 0;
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
