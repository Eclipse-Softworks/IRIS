// Run as a standalone process with IRIS_MEM_REPORT=1 and IRIS_LEAK_CHECK=1.
#include "iris_runtime.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include <time.h>

static void repeat(const char *unit, int n, int loops) {
    size_t width = strlen(unit);
    clock_t start = clock();
    for (int i = 0; i < loops; ++i) {
        char *s = iris_str_repeat(unit, n);
        iris_retain_kind(s, IRIS_RC_STR);
        size_t bytes = width * n;
        assert(strlen(s) == bytes);
        assert(memcmp(s + bytes - width, unit, width) == 0);
        assert(s[(size_t)i % bytes] == unit[i % width]);
        iris_release_kind(s, IRIS_RC_STR);
    }
    printf("repeat_%zu_ms=%.3f\n", width, (clock() - start) * 1000.0 / CLOCKS_PER_SEC);
}

static void lists(int size, int count) {
    IrisList *items[8192];
    assert(count <= 8192);
    clock_t start = clock();
    for (int pass = 0; pass < 32; ++pass) {
        for (int i = 0; i < count; ++i) {
            IrisList *xs = iris_list_new();
            iris_retain_kind(xs, IRIS_RC_LIST);
            items[i] = xs;
            for (int j = 0; j < size; ++j) {
                if (i % 2)
                    iris_list_push_i64(xs, j);
                else
                    iris_list_push_f64(xs, j + 0.5);
            }
        }
        for (int i = 0; i < count; ++i) {
            IrisList *xs = items[i];
            if (i % 2)
                assert(iris_list_get_i64(xs, size - 1) == size - 1);
            else
                assert(iris_list_get_f64(xs, size - 1) == size - 0.5);
            iris_release_kind(xs, IRIS_RC_LIST);
        }
    }
    printf("list_%d_ms=%.3f\n", size, (clock() - start) * 1000.0 / CLOCKS_PER_SEC);
}

int main(int argc, char **argv) {
    if (argc == 2 && !strcmp(argv[1], "small")) {
        lists(3, 8192);
    } else if (argc == 2 && !strcmp(argv[1], "large")) {
        lists(1025, 128);
    } else {
        repeat("x", 32771, 2048);
        repeat("abc", 10923, 2048);
    }
    return 0;
}
