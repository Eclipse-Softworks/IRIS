// Benchmark Game: Pidigits (the first 3,000 digits of pi, one after the other, with large whole numbers)
// C has no large whole numbers of its own: the few steps that are needed are written out,
// with nine decimal digits to a group, the lowest group first.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define GROUP 1000000000
#define ROOM 6000

typedef struct {
    int64_t* g;
    int len;
} Big;

static Big big(int64_t n) {
    Big b = {calloc(ROOM, sizeof(int64_t)), n > 0};
    b.g[0] = n;
    return b;
}

// Drops empty groups at the top. A number below zero has a highest group below zero.
static void tidy(Big* a) {
    while (a->len) {
        int64_t top = a->g[a->len - 1];
        if (top != 0 && !(top == -1 && a->len > 1)) break;
        a->len--;
        if (top) a->g[a->len - 1] -= GROUP;
    }
}

// a = a * by + b * times
static void change(Big* a, int64_t by, const Big* b, int64_t times) {
    int64_t carry = 0;
    int blen = b ? b->len : 0;
    for (int i = 0; i < a->len || i < blen || carry; i++) {
        if (i == a->len) a->g[a->len++] = 0;
        int64_t part = a->g[i] * by + (i < blen ? b->g[i] * times : 0) + carry;
        if (i >= blen && i == a->len - 1 && part > -GROUP && part < GROUP) {
            a->g[i] = part;
            break;
        }
        carry = part / GROUP - (part % GROUP < 0);
        a->g[i] = part - carry * GROUP;
    }
    tidy(a);
}

// b is not below zero
static int compare(const Big* a, const Big* b) {
    if (a->len && a->g[a->len - 1] < 0) return -1;
    if (a->len != b->len) return a->len < b->len ? -1 : 1;
    for (int i = a->len - 1; i >= 0; i--) {
        if (a->g[i] != b->g[i]) return a->g[i] < b->g[i] ? -1 : 1;
    }
    return 0;
}

int main(void) {
    const int n = 3000;
    Big num = big(1), acc = big(0), den = big(1), rest = big(0);
    int64_t k = 0, odd = 1, check = 0;
    char last[11] = {0};
    for (int found = 0; found < n;) {
        k++;
        odd += 2;
        change(&acc, odd, &num, 2 * odd);
        change(&num, k, NULL, 0);
        change(&den, odd, NULL, 0);
        if (compare(&acc, &num) < 0) continue;
        memcpy(rest.g, acc.g, (size_t)acc.len * sizeof(int64_t));
        rest.len = acc.len;
        change(&rest, 1, &num, 3);
        int digit = 0;
        while (compare(&rest, &den) >= 0) {
            change(&rest, 1, &den, -1);
            digit++;
        }
        change(&rest, 1, &num, 1);
        if (compare(&rest, &den) >= 0) continue;
        check = (check * 31 + digit) % 1000000007;
        found++;
        if (found > n - 10) last[found - n + 9] = (char)('0' + digit);
        change(&acc, 10, &den, -10 * digit);
        change(&num, 10, NULL, 0);
    }
    printf("%s\n%lld\n", last, (long long)check);
    return 0;
}
