// Benchmark Game: Regex-Redux (nine searches and five replacements in 500,000 letters of DNA, made by the program)
// With PCRE2 and its compiler, as C has no regular expressions of its own.
#define PCRE2_CODE_UNIT_WIDTH 8
#define PCRE2_STATIC
#include <pcre2.h>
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

static pcre2_code* compiled(const char* pattern) {
    int error;
    PCRE2_SIZE at;
    pcre2_code* code = pcre2_compile((PCRE2_SPTR)pattern, PCRE2_ZERO_TERMINATED, 0, &error, &at, NULL);
    pcre2_jit_compile(code, PCRE2_JIT_COMPLETE);
    return code;
}

// Counts the matches; with `by` it writes the text with all of them replaced to `to`.
static int64_t search(const char* pattern, const uint8_t* text, size_t len, const char* by, uint8_t* to, size_t* to_len) {
    pcre2_code* code = compiled(pattern);
    pcre2_match_data* match = pcre2_match_data_create_from_pattern(code, NULL);
    PCRE2_SIZE* range = pcre2_get_ovector_pointer(match);
    size_t from = 0, n = 0, by_len = by ? strlen(by) : 0;
    int64_t count = 0;
    while (pcre2_match(code, text, len, from, 0, match, NULL) > 0) {
        count++;
        if (by) {
            memcpy(to + n, text + from, range[0] - from);
            n += range[0] - from;
            memcpy(to + n, by, by_len);
            n += by_len;
        }
        from = range[1];
    }
    if (by) {
        memcpy(to + n, text + from, len - from);
        *to_len = n + len - from;
    }
    pcre2_match_data_free(match);
    pcre2_code_free(code);
    return count;
}

int main(void) {
    const int64_t n = 50000;
    out = malloc((size_t)(n * 11));
    uint8_t* next = malloc((size_t)(n * 22));
    repeat_fasta(">ONE Homo sapiens alu\n", ALU, 2 * n);
    random_fasta(">TWO IUB ambiguity codes\n", IUB, IUB_P, 15, 3 * n);
    random_fasta(">THREE Homo sapiens frequency\n", HOMO, HOMO_P, 4, 5 * n);
    uint8_t* text = malloc((size_t)(n * 22));
    size_t before = out_len, len;
    search(">[^\n]*\n|\n", out, out_len, "", text, &len);
    size_t clean = len;
    const char* patterns[] = {
        "agggtaaa|tttaccct",
        "[cgt]gggtaaa|tttaccc[acg]",
        "a[act]ggtaaa|tttacc[agt]t",
        "ag[act]gtaaa|tttac[agt]ct",
        "agg[act]taaa|ttta[agt]cct",
        "aggg[acg]aaa|ttt[cgt]ccc",
        "agggt[cgt]aa|tt[acg]accct",
        "agggta[cgt]a|t[acg]taccct",
        "agggtaa[cgt]|[acg]ttaccct",
    };
    for (int i = 0; i < 9; i++) printf("%lld\n", (long long)search(patterns[i], text, len, NULL, NULL, NULL));
    const char* changes[][2] = {
        {"tHa[Nt]", "<4>"},
        {"aND|caN|Ha[DS]|WaS", "<3>"},
        {"a[NSt]|BY", "<2>"},
        {"<[^>]*>", "|"},
        {"\\|[^|][^|]*\\|", "-"},
    };
    for (int i = 0; i < 5; i++) {
        search(changes[i][0], text, len, changes[i][1], next, &len);
        uint8_t* old = text;
        text = next;
        next = old;
    }
    printf("%zu %zu %zu\n", before, clean, len);
    free(out);
    free(text);
    free(next);
    return 0;
}
