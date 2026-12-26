/* A tiny library with known-answer functions, so the FFI surface can be
 * asserted against values rather than "it did not crash". */
#include <string.h>
#include <stdint.h>
#if defined(_WIN32) || defined(__CYGWIN__)
#define FFI_EXPORT __declspec(dllexport)
#else
#define FFI_EXPORT __attribute__((visibility("default")))
#endif

FFI_EXPORT int64_t t_zero(void)                             { return 7; }
FFI_EXPORT int64_t t_one(int64_t a)                         { return a * 2; }
FFI_EXPORT int64_t t_two(int64_t a, int64_t b)              { return a + b; }
FFI_EXPORT int64_t t_three(int64_t a, int64_t b, int64_t c) { return a + b + c; }
FFI_EXPORT int64_t t_seven(
    int64_t a, int64_t b, int64_t c, int64_t d, int64_t e, int64_t f, int64_t g) {
    return a + 2*b + 3*c + 4*d + 5*e + 6*f + 7*g;
}
FFI_EXPORT int64_t t_eight(
    int64_t a, int64_t b, int64_t c, int64_t d,
    int64_t e, int64_t f, int64_t g, int64_t h) {
    return a + 2*b + 3*c + 4*d + 5*e + 6*f + 7*g + 8*h;
}
FFI_EXPORT double  t_f64_one(int64_t a)                     { return (double)a / 2.0; }
FFI_EXPORT double  t_f64_two(int64_t a, int64_t b)          { return (double)(a + b) / 4.0; }
FFI_EXPORT const char* t_str(void)                          { return "hello-ffi"; }
/* Three arguments into a double, a string and a void function: native code
 * passed only the first two of them (known-issues #161). */
static int64_t g_last_void = 0;
FFI_EXPORT double  t_f64_three(int64_t a, int64_t b, int64_t c) { return (double)(a + 2*b + 4*c) / 8.0; }
FFI_EXPORT const char* t_str_three(int64_t a, int64_t b, int64_t c) { return (a == 1 && b == 2 && c == 3) ? "three-ok" : "three-wrong"; }
FFI_EXPORT void    t_void_three(int64_t a, int64_t b, int64_t c) { g_last_void = a + 10*b + 100*c; }
FFI_EXPORT int64_t t_last_void(void)                       { return g_last_void; }
FFI_EXPORT int64_t t_fill(char* buf, int64_t max) {
    const char* src = "world";
    if (!buf || max < 6) return 0;
    strncpy(buf, src, (size_t)max - 1);
    buf[max - 1] = '\0';
    return 1;
}
/* Every kind of argument and result, for the `c_call_*` functions. Each result
 * depends on the place of every argument. */
FFI_EXPORT double  t_mixed(int64_t a, double b, int64_t c, double d, float e, const char* f) {
    return (double)a + 10.0*b + 100.0*(double)c + 1000.0*d + 10000.0*(double)e + 100000.0*(double)strlen(f);
}
FFI_EXPORT float   t_half(float a, int32_t b, float c)       { return a - (float)b * c; }
FFI_EXPORT double  t_eight_reals(double a, double b, double c, double d, double e, double f, double g, double h) {
    return a + 2*b + 3*c + 4*d + 5*e + 6*f + 7*g + 8*h;
}
FFI_EXPORT double  t_long_mix(int64_t a, int64_t b, int64_t c, double d, int64_t e, double f, int64_t g, float h) {
    return (double)(a + 2*b + 3*c + 5*e + 7*g) + 4*d + 6*f + 8*(double)h;
}
/* More arguments than any call passed before. */
FFI_EXPORT int64_t t_twenty(
    int64_t a, int64_t b, int64_t c, int64_t d, int64_t e, int64_t f, int64_t g,
    int64_t h, int64_t i, int64_t j, int64_t k, int64_t l, int64_t m, int64_t n,
    int64_t o, int64_t p, int64_t q, int64_t r, int64_t s, int64_t t) {
    return a + b + c + d + e + f + g + h + i + j + k + l + 100*(m + n + o + p + q + r + s) + 10000*t;
}
/* Real arguments of the plain `ffi_call_*`, one for each kind of result. */
FFI_EXPORT double  t_half_of(double a)                       { return a / 2.0; }
FFI_EXPORT int64_t t_whole_of(double a, int64_t b)           { return (int64_t)a + b; }
FFI_EXPORT const char* t_sign(double a)                      { return a < 0.0 ? "minus" : "plus"; }
FFI_EXPORT void    t_keep(double a, int64_t b)               { g_last_void = (int64_t)(a * (double)b); }
FFI_EXPORT int32_t t_int(int32_t a)                          { return -a; }
FFI_EXPORT _Bool   t_is_big(double a)                        { return a > 100.0; }
FFI_EXPORT double  t_sum(const double* xs, int64_t n)        { double s = 0; for (int64_t i = 0; i < n; i++) s += xs[i]; return s; }
FFI_EXPORT void    t_squares(int64_t* out, int32_t n)        { for (int32_t i = 0; i < n; i++) out[i] = (int64_t)i * i; }
