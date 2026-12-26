/* float_test.c -- scalar FP arithmetic/conversion + FP host calls.
 * Prints deterministic values; returns 0 only if checks pass. */
#include <stdio.h>
#include <math.h>

int main(void)
{
    double a = 1.5, b = 2.25;
    double sum = a + b;          /* 3.75 */
    double prod = a * b;         /* 3.375 */
    double quot = a / b;         /* 0.666667 */
    float fs = 0.5f + 1.25f;     /* 1.75 */
    double root = sqrt(16.0);    /* host FP call, FP return: 4 */
    double pw = pow(2.0, 10.0);  /* 2 FP args: 1024 */
    double fl = floor(3.75);     /* 3 */
    double fm = fma(2.0, 3.0, 0.5); /* 6.5 */
    int ti = (int)(a * 10.0);    /* 15 via fcvt */
    double back = (double)ti;    /* 15 via scvtf */
    unsigned ui = (unsigned)(b * 4.0); /* 9 via fcvtzu-ish path */

    printf("sum=%f prod=%f quot=%f fs=%.2f\n", sum, prod, quot, (double)fs);
    printf("sqrt=%f pow=%.1f floor=%.1f fma=%f\n", root, pw, fl, fm);
    printf("ti=%d back=%.1f ui=%u\n", ti, back, ui);
    printf("mix %d %f %s %g\n", 42, 2.5, "ok", 0.25);

    int ok = (sum == 3.75 && prod == 3.375 && fs == 1.75f && root == 4.0 &&
              pw == 1024.0 && fl == 3.0 && fm == 6.5 && ti == 15 && back == 15.0 && ui == 9);
    printf("float_test: %s\n", ok ? "PASS" : "FAIL");
    return ok ? 0 : 1;
}
