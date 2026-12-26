/*
 * malloc_test.c -- heap allocator test (arm64-apple-macosx).
 *
 * Exercises the libSystem heap surface tl-run must shim: malloc,
 * calloc, realloc, free, and free(NULL). Prints one "<check>=1" line
 * per check, then "malloc_test: PASS" and exits 0. On the first failed
 * check it prints that check as "=0", then "malloc_test: FAIL", and
 * exits 1 -- so the first mismatching line in a diff names the failure.
 *
 * Deliberately NOT asserted (implementation-defined / would make the
 * expected output non-deterministic):
 *   - malloc(0) returning NULL vs. a unique pointer;
 *   - any actual pointer value, or that a freed block is reused at the
 *     same address (only that a post-free allocation is usable);
 *   - huge/overflowing requests (separate optional case in 12-tests.md).
 *
 * This file REQUIRES the libSystem build: it must not be compiled with
 * -nostdlib / -DTL_NOSTDLIB, where no malloc exists. No stdio/printf.
 */

#if defined(TL_NOSTDLIB)
#error "malloc_test.c requires libSystem: do not build with -nostdlib / -DTL_NOSTDLIB"
#endif

extern long write(int fd, const void *buf, unsigned long len);
extern void exit(int code) __attribute__((noreturn));
extern void *malloc(unsigned long size);
extern void *calloc(unsigned long nmemb, unsigned long size);
extern void *realloc(void *ptr, unsigned long size);
extern void free(void *ptr);

static void tl_write_all(int fd, const char *buf, unsigned long len)
{
    while (len > 0) {
        long n = write(fd, buf, len);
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

int main(int argc, char **argv)
{
    unsigned char *p;
    unsigned char *q;
    unsigned char *r;
    unsigned char *s;
    int i;
    int ok;

    (void)argc;
    (void)argv;

    /* malloc: non-NULL, 16-byte aligned (arm64 macOS allocator), writable. */
    p = (unsigned char *)malloc(16);
    if (p == (unsigned char *)0) {
        tl_write_str("malloc_nonnull=0\n");
        goto fail;
    }
    tl_write_str("malloc_nonnull=1\n");

    if (((unsigned long)p & 15UL) != 0UL) {
        tl_write_str("malloc_align16=0\n");
        goto fail;
    }
    tl_write_str("malloc_align16=1\n");

    for (i = 0; i < 16; i++)
        p[i] = (unsigned char)('A' + i);
    ok = 1;
    for (i = 0; i < 16; i++) {
        if (p[i] != (unsigned char)('A' + i))
            ok = 0;
    }
    if (!ok) {
        tl_write_str("malloc_write_read=0\n");
        goto fail;
    }
    tl_write_str("malloc_write_read=1\n");

    /* calloc: non-NULL, zero-filled, and distinct from the live block. */
    q = (unsigned char *)calloc(8, 4);
    if (q == (unsigned char *)0) {
        tl_write_str("calloc_nonnull=0\n");
        goto fail;
    }
    tl_write_str("calloc_nonnull=1\n");

    ok = 1;
    for (i = 0; i < 32; i++) {
        if (q[i] != 0)
            ok = 0;
    }
    if (!ok) {
        tl_write_str("calloc_zero=0\n");
        goto fail;
    }
    tl_write_str("calloc_zero=1\n");

    if (q == p) {
        tl_write_str("calloc_distinct=0\n");
        goto fail;
    }
    tl_write_str("calloc_distinct=1\n");

    /* realloc grow 16 -> 64: non-NULL and the old contents survive.
     * (Same or new address -- either is a PASS.) */
    r = (unsigned char *)realloc(p, 64);
    if (r == (unsigned char *)0) {
        tl_write_str("realloc_nonnull=0\n");
        goto fail;
    }
    tl_write_str("realloc_nonnull=1\n");

    ok = 1;
    for (i = 0; i < 16; i++) {
        if (r[i] != (unsigned char)('A' + i))
            ok = 0;
    }
    if (!ok) {
        tl_write_str("realloc_preserve=0\n");
        goto fail;
    }
    tl_write_str("realloc_preserve=1\n");

    /* Free both blocks, then prove allocation still works afterwards.
     * Pointer reuse itself is not asserted. */
    free(r);
    free(q);

    s = (unsigned char *)malloc(16);
    if (s == (unsigned char *)0) {
        tl_write_str("after_free_alloc=0\n");
        goto fail;
    }
    s[0] = 'Z';
    s[15] = 'z';
    if (s[0] != 'Z' || s[15] != 'z') {
        tl_write_str("after_free_alloc=0\n");
        goto fail;
    }
    tl_write_str("after_free_alloc=1\n");
    free(s);

    /* free(NULL) must be a no-op. */
    free((void *)0);
    tl_write_str("free_null_survived=1\n");

    tl_write_str("malloc_test: PASS\n");
    return 0;

fail:
    tl_write_str("malloc_test: FAIL\n");
    return 1;
}
