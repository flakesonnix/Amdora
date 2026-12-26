/* neon_test.c -- NEON subset: vector FP, shifts (reg/imm), widening mul/add,
 * fixed-point conversions. Expected values are hard-coded scalars. */
#include <stdio.h>
#include <arm_neon.h>

static int fails = 0;
static void chk_f(const char *what, float got, float want)
{
    if (got != want) { printf("FAIL %s got=%f want=%f\n", what, (double)got, (double)want); fails++; }
}
static void chk_i(const char *what, long long got, long long want)
{
    if (got != want) { printf("FAIL %s got=%lld want=%lld\n", what, got, want); fails++; }
}

int main(void)
{
    /* --- vector FP arithmetic --- */
    float32x4_t fa = {1.5f, 2.25f, -3.0f, 4.0f};
    float32x4_t fb = {2.0f, 0.5f, 1.5f, -1.0f};
    float32x4_t fc = {0.5f, 4.0f, 2.0f, 0.25f};
    float32x4_t fr = vfmaq_f32(fa, fb, fc);       /* a + b*c */
    chk_f("vfma0", vgetq_lane_f32(fr, 0), 2.5f);
    chk_f("vfma1", vgetq_lane_f32(fr, 1), 4.25f);
    chk_f("vfma2", vgetq_lane_f32(fr, 2), 0.0f);
    chk_f("vfma3", vgetq_lane_f32(fr, 3), 3.75f);
    float32x4_t fadd = vaddq_f32(fa, fb);
    chk_f("vadd0", vgetq_lane_f32(fadd, 0), 3.5f);
    chk_f("vadd2", vgetq_lane_f32(fadd, 2), -1.5f);
    chk_f("vmul3", vgetq_lane_f32(vmulq_f32(fa, fb), 3), -4.0f);
    chk_f("vfmax", vgetq_lane_f32(vmaxq_f32(fa, fb), 1), 2.25f);
    chk_f("vfmin", vgetq_lane_f32(vminq_f32(fa, fb), 2), -3.0f);
    chk_f("vfabs", vgetq_lane_f32(vabsq_f32(fa), 2), 3.0f);
    chk_f("vfneg", vgetq_lane_f32(vnegq_f32(fa), 0), -1.5f);

    /* --- integer multiply/add/shifts --- */
    int32x4_t ia = {100, -200, 30000, -40000};
    int32x4_t ib = {3, -4, 5, -6};
    int32x4_t im = vmulq_s32(ia, ib);
    chk_i("vmul0", vgetq_lane_s32(im, 0), 300);
    chk_i("vmul2", vgetq_lane_s32(im, 2), 150000);
    chk_i("vmul3", vgetq_lane_s32(im, 3), 240000);
    int32x4_t ish = {2, 1, 3, 0};
    int32x4_t isl = vshlq_s32(ia, ish);
    chk_i("vshl_reg0", vgetq_lane_s32(isl, 0), 400);
    chk_i("vshl_reg2", vgetq_lane_s32(isl, 2), 240000);
    chk_i("vshl_reg_neg", vgetq_lane_s32(vshlq_s32(ia, (int32x4_t){-1,0,0,0}), 0), 50);
    chk_i("vshl_imm2", vgetq_lane_s32(vshlq_n_s32(ia, 2), 1), -800);
    chk_i("vshr_imm2", vgetq_lane_s32(vshrq_n_s32(ia, 2), 1), -50);
    chk_i("vshr_imm2b", vgetq_lane_s32(vshrq_n_s32(ia, 2), 2), 7500);
    chk_i("vqshl_imm_sat", vgetq_lane_s32(vqshlq_n_s32(ia, 20), 2), 2147483647LL);

    /* --- widening ops --- */
    int16x8_t ha = {1000, -2000, 3000, -4000, 5000, -6000, 7000, -8000};
    int16x8_t hb = {3, -4, 5, -6, 7, -8, 9, -10};
    int32x4_t wmul = vmull_s16(vget_low_s16(ha), vget_low_s16(hb));
    chk_i("vmull0", vgetq_lane_s32(wmul, 0), 3000);
    chk_i("vmull1", vgetq_lane_s32(wmul, 1), 8000);
    chk_i("vmull3", vgetq_lane_s32(wmul, 3), 24000);
    int32x4_t wmla = vmlal_s16(wmul, vget_low_s16(ha), vget_low_s16(hb));
    chk_i("vmlal0", vgetq_lane_s32(wmla, 0), 6000);
    int32x4_t wadd = vaddl_s16(vget_low_s16(ha), vget_low_s16(hb));
    chk_i("vaddl0", vgetq_lane_s32(wadd, 0), 1003);
    chk_i("vaddl1", vgetq_lane_s32(wadd, 1), -2004);
    int32x4_t wsub = vsubl_s16(vget_low_s16(ha), vget_low_s16(hb));
    chk_i("vsubl2", vgetq_lane_s32(wsub, 2), 2995);

    /* --- vector conversions --- */
    float32x4_t fv = {2.5f, -2.5f, 3.75f, -0.5f};
    int32x4_t cv = vcvtq_s32_f32(fv);
    chk_i("vcvt_s0", vgetq_lane_s32(cv, 0), 2);
    chk_i("vcvt_s1", vgetq_lane_s32(cv, 1), -2);
    chk_i("vcvt_s2", vgetq_lane_s32(cv, 2), 3);
    int32x4_t iv = {1, -2, 3, -4};
    chk_f("vcvt_f1", vgetq_lane_f32(vcvtq_f32_s32(iv), 1), -2.0f);
    chk_f("vcvt_n_f", vgetq_lane_f32(vcvtq_n_f32_s32(iv, 2), 2), 0.75f);
    float32x4_t rv = {2.5f, -2.5f, 0.5f, 1.5f};
    int32x4_t rn = vcvtnq_s32_f32(rv);
    chk_i("vcvtn0", vgetq_lane_s32(rn, 0), 2);
    chk_i("vcvtn1", vgetq_lane_s32(rn, 1), -2);
    chk_i("vcvtn2", vgetq_lane_s32(rn, 2), 0);
    chk_i("vcvtn3", vgetq_lane_s32(rn, 3), 2);

    /* --- dup / set lane --- */
    int32x4_t dup = vdupq_n_s32(7);
    chk_i("vdup", vgetq_lane_s32(dup, 3), 7);
    chk_i("vset", vgetq_lane_s32(vsetq_lane_s32(9, dup, 2), 2), 9);

    printf("neon_test: %s\n", fails ? "FAIL" : "PASS");
    return fails ? 1 : 0;
}
