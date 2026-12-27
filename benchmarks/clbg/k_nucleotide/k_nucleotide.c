// Benchmark Game: K-Nucleotide (how often short pieces occur in a DNA sequence of 1,000,000 letters)
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static const char HOMO[] = "acgt";
static const double HOMO_P[] = {0.3029549426680, 0.1979883004921, 0.1975473066391, 0.3015094502008};

static int64_t seed = 42;

static double next_random(void) {
    seed = (seed * 3877 + 29573) % 139968;
    return (double)seed / 139968.0;
}

typedef struct {
    uint64_t key;  // the piece, two bits a letter, plus 1; 0 is an empty place
    int64_t count;
} Entry;

typedef struct {
    Entry* entries;
    size_t cap, len;
} Counts;

static size_t place(const Counts* m, uint64_t key) {
    size_t i = (size_t)((key * 0x9E3779B97F4A7C15ull) >> 20) & (m->cap - 1);
    while (m->entries[i].key && m->entries[i].key != key) i = (i + 1) & (m->cap - 1);
    return i;
}

static void add(Counts* m, uint64_t key, int64_t n) {
    if (m->len * 2 >= m->cap) {
        Counts bigger = {calloc(m->cap * 2, sizeof(Entry)), m->cap * 2, 0};
        for (size_t i = 0; i < m->cap; i++) {
            if (m->entries[i].key) add(&bigger, m->entries[i].key, m->entries[i].count);
        }
        free(m->entries);
        *m = bigger;
    }
    size_t i = place(m, key);
    if (!m->entries[i].key) {
        m->entries[i].key = key;
        m->len++;
    }
    m->entries[i].count += n;
}

static Counts count(const uint8_t* codes, int64_t n, int size) {
    Counts m = {calloc(64, sizeof(Entry)), 64, 0};
    uint64_t mask = (1ull << (2 * size)) - 1, key = 0;
    for (int64_t i = 0; i < n; i++) {
        key = (key * 4 + codes[i]) & mask;
        if (i >= size - 1) add(&m, key + 1, 1);
    }
    return m;
}

static const char LETTERS[] = "ACGT";

int main(void) {
    const int64_t n = 1000000;
    uint8_t* codes = malloc((size_t)n);
    double upto[4], sum = 0.0;
    for (int i = 0; i < 4; i++) {
        sum += HOMO_P[i];
        upto[i] = sum;
    }
    for (int64_t i = 0; i < n; i++) {
        double r = next_random();
        int k = 0;
        while (k < 3 && r >= upto[k]) k++;
        codes[i] = (uint8_t)k;
    }
    for (int size = 1; size <= 2; size++) {
        Counts m = count(codes, n, size);
        int64_t check = 0;
        for (uint64_t key = 0; key < (1ull << (2 * size)); key++) check = (check * 31 + m.entries[place(&m, key + 1)].count) % 1000000007;
        printf("%lld\n", (long long)check);
        free(m.entries);
    }
    const char* pieces[] = {"GGT", "GGTA", "GGTATT", "GGTATTTTAATT", "GGTATTTTAATTTATAGT"};
    for (int p = 0; p < 5; p++) {
        int size = (int)strlen(pieces[p]);
        uint64_t key = 0;
        for (int i = 0; i < size; i++) key = key * 4 + (uint64_t)(strchr(LETTERS, pieces[p][i]) - LETTERS);
        Counts m = count(codes, n, size);
        printf("%lld %zu\n", (long long)m.entries[place(&m, key + 1)].count, m.len);
        free(m.entries);
    }
    free(codes);
    return 0;
}
