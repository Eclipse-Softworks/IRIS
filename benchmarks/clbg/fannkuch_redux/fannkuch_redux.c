#include <stdint.h>
#include <stdio.h>

int main(void) {
    const int64_t n = 10;
    int64_t p[10], perm[10], count[10];
    for (int64_t i = 0; i < n; i++) {
        p[i] = i;
        perm[i] = 0;
        count[i] = 0;
    }

    int64_t r = n;
    int64_t perm_count = 0;
    int64_t max_flips = 0;
    int64_t checksum = 0;

    for (;;) {
        while (r != 1) {
            count[r - 1] = r;
            r--;
        }

        for (int64_t i = 0; i < n; i++) {
            perm[i] = p[i];
        }

        int64_t flips = 0;
        int64_t k = perm[0];
        while (k != 0) {
            int64_t lo = 0;
            int64_t hi = k;
            while (lo < hi) {
                int64_t t = perm[lo];
                perm[lo] = perm[hi];
                perm[hi] = t;
                lo++;
                hi--;
            }
            flips++;
            k = perm[0];
        }

        if (flips > max_flips) {
            max_flips = flips;
        }
        checksum += (perm_count % 2 == 0) ? flips : -flips;

        for (;;) {
            if (r == n) {
                printf("%lld\n%lld\n", (long long)checksum, (long long)max_flips);
                return 0;
            }
            int64_t p0 = p[0];
            for (int64_t i = 0; i < r; i++) {
                p[i] = p[i + 1];
            }
            p[r] = p0;
            count[r]--;
            if (count[r] > 0) {
                break;
            }
            r++;
        }
        perm_count++;
    }
}
