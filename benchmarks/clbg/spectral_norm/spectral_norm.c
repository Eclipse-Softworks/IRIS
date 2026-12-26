#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

static inline double eval_a(int64_t i, int64_t j) {
    int64_t ij = i + j;
    return 1.0 / (double)((ij * (ij + 1)) / 2 + i + 1);
}

static void mul_av(int64_t n, const double* v, double* av) {
    for (int64_t i = 0; i < n; i++) {
        double sum = 0.0;
        for (int64_t j = 0; j < n; j++) {
            sum += eval_a(i, j) * v[j];
        }
        av[i] = sum;
    }
}

static void mul_atv(int64_t n, const double* v, double* atv) {
    for (int64_t i = 0; i < n; i++) {
        double sum = 0.0;
        for (int64_t j = 0; j < n; j++) {
            sum += eval_a(j, i) * v[j];
        }
        atv[i] = sum;
    }
}

static void mul_atav(int64_t n, const double* v, double* tmp, double* out) {
    mul_av(n, v, tmp);
    mul_atv(n, tmp, out);
}

int main(void) {
    const int64_t n = 2000;
    double* u = (double*)malloc((size_t)n * sizeof(double));
    double* v = (double*)malloc((size_t)n * sizeof(double));
    double* tmp = (double*)malloc((size_t)n * sizeof(double));
    for (int64_t i = 0; i < n; i++) {
        u[i] = 1.0;
        v[i] = 0.0;
        tmp[i] = 0.0;
    }
    for (int it = 0; it < 10; it++) {
        mul_atav(n, u, tmp, v);
        mul_atav(n, v, tmp, u);
    }
    double vbv = 0.0, vv = 0.0;
    for (int64_t i = 0; i < n; i++) {
        vbv += u[i] * v[i];
        vv += v[i] * v[i];
    }
    double norm = sqrt(vbv / vv);
    printf("%lld\n", (long long)(norm * 1000000000.0));
    free(u);
    free(v);
    free(tmp);
    return 0;
}
