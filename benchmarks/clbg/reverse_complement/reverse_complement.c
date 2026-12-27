// Benchmark Game: Reverse-Complement (three DNA sequences of 10,000,000 letters in all, made by the program)
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static const char ALU[] = "GGCCGGGCGCGGTGGCTCACGCCTGTAATCCCAGCACTTTGGGAGGCCGAGGCGGGCGGATCACCTGAGGTCAGGAGTTCGAGACCAGCCTGGCCAACATGGTGAAACCCCGTCTCTACTAAAAATACAAAAATTAGCCGGGCGTGGTGGCGCGCGCCTGTAATCCCAGCTACTCGGGAGGCTGAGGCAGGAGAATCGCTTGAACCCGGGAGGCGGAGGTTGCAGTGAGCCGAGATCGCGCCACTGCACTCCAGCCTGGGCGACAGAGCGAGACTCCGTCTCAAAAA";
static const char IUB[] = "acgtBDHKMNRSVWY";
static const double IUB_P[] = {0.27, 0.12, 0.12, 0.27, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02};
static const char HOMO[] = "acgt";
static const double HOMO_P[] = {0.3029549426680, 0.1979883004921, 0.1975473066391, 0.3015094502008};

static int64_t seed = 42;

static double next_random(void) {
    seed = (seed * 3877 + 29573) % 139968;
    return (double)seed / 139968.0;
}

static int64_t check = 0;
static int64_t written = 0;

static void repeat_letters(uint8_t* to, const char* source, int64_t n) {
    size_t at = 0, size = strlen(source);
    for (int64_t i = 0; i < n; i++) {
        to[i] = (uint8_t)source[at];
        if (++at == size) at = 0;
    }
}

static void random_letters(uint8_t* to, const char* letters, const double* shares, int count, int64_t n) {
    double upto[16];
    double sum = 0.0;
    for (int i = 0; i < count; i++) {
        sum += shares[i];
        upto[i] = sum;
    }
    for (int64_t i = 0; i < n; i++) {
        double r = next_random();
        int k = 0;
        while (k < count - 1 && r >= upto[k]) k++;
        to[i] = (uint8_t)letters[k];
    }
}

static void reverse_complement(uint8_t* s, int64_t n, const uint8_t* other) {
    int64_t low = 0, high = n - 1;
    while (low < high) {
        uint8_t c = other[s[low]];
        s[low++] = other[s[high]];
        s[high--] = c;
    }
    if (low == high) s[low] = other[s[low]];
}

static void report(const uint8_t* s, int64_t n) {
    for (int64_t i = 0; i < n; i++) check = (check * 31 + s[i]) % 1000000007;
    written += n;
}

int main(void) {
    const int64_t n = 1000000;
    uint8_t other[256] = {0};
    const char* from = "ACGTUMRWSYKVHDBN";
    const char* to = "TGCAAKYWSRMBDHVN";
    for (int i = 0; from[i]; i++) {
        other[(uint8_t)from[i]] = (uint8_t)to[i];
        other[(uint8_t)from[i] + 32] = (uint8_t)to[i];
    }
    uint8_t* one = malloc((size_t)(2 * n));
    uint8_t* two = malloc((size_t)(3 * n));
    uint8_t* three = malloc((size_t)(5 * n));
    repeat_letters(one, ALU, 2 * n);
    random_letters(two, IUB, IUB_P, 15, 3 * n);
    random_letters(three, HOMO, HOMO_P, 4, 5 * n);
    reverse_complement(one, 2 * n, other);
    reverse_complement(two, 3 * n, other);
    reverse_complement(three, 5 * n, other);
    report(one, 2 * n);
    report(two, 3 * n);
    report(three, 5 * n);
    printf("%lld\n%lld\n", (long long)written, (long long)check);
    free(one);
    free(two);
    free(three);
    return 0;
}
