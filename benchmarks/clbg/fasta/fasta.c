// Benchmark Game: Fasta (N = 1,000,000; three DNA sequences of 10,000,000 letters in all)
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

static uint8_t* out;
static size_t out_len;

static void put_text(const char* text) {
    size_t n = strlen(text);
    memcpy(out + out_len, text, n);
    out_len += n;
}

static void repeat_fasta(const char* header, const char* source, int64_t n) {
    put_text(header);
    size_t at = 0, size = strlen(source);
    for (int64_t i = 0; i < n; i++) {
        out[out_len++] = (uint8_t)source[at];
        if (++at == size) at = 0;
        if (i % 60 == 59 || i == n - 1) out[out_len++] = '\n';
    }
}

static void random_fasta(const char* header, const char* letters, const double* shares, int count, int64_t n) {
    put_text(header);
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
        out[out_len++] = (uint8_t)letters[k];
        if (i % 60 == 59 || i == n - 1) out[out_len++] = '\n';
    }
}

int main(void) {
    const int64_t n = 1000000;
    out = malloc((size_t)(n * 11));
    repeat_fasta(">ONE Homo sapiens alu\n", ALU, 2 * n);
    random_fasta(">TWO IUB ambiguity codes\n", IUB, IUB_P, 15, 3 * n);
    random_fasta(">THREE Homo sapiens frequency\n", HOMO, HOMO_P, 4, 5 * n);
    int64_t check = 0;
    for (size_t i = 0; i < out_len; i++) check = (check * 31 + out[i]) % 1000000007;
    printf("%zu\n%lld\n", out_len, (long long)check);
    free(out);
    return 0;
}
