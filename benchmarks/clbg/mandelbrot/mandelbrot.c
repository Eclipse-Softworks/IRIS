#include <stdint.h>
#include <stdio.h>

int main(void) {
    const int64_t size = 2000;
    const double inv = 2.0 / (double)size;
    int64_t total_in = 0;
    int64_t xor_sum = 0;

    for (int64_t y = 0; y < size; y++) {
        double ci = inv * (double)y - 1.0;
        for (int64_t x = 0; x < size; x++) {
            double cr = inv * (double)x - 1.5;
            double zr = 0.0, zi = 0.0, tr = 0.0, ti = 0.0;
            int k = 0;
            while (k < 50 && (tr + ti <= 4.0)) {
                zi = 2.0 * zr * zi + ci;
                zr = tr - ti + cr;
                tr = zr * zr;
                ti = zi * zi;
                k++;
            }
            if (tr + ti <= 4.0) {
                total_in++;
                xor_sum += (y * size + x);
            }
        }
    }
    printf("%lld\n%lld\n", (long long)total_in, (long long)xor_sum);
    return 0;
}
