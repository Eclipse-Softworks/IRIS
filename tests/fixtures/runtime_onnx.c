// ONNX shim fixture: repeated failures followed by successful inference.
//
//   runtime_onnx <mode> <fixtures_dir> <work_dir> <cycles>
//
//   check     every failure path the shim reports, failed loads included, then
//             inference on identity.onnx, add_const.onnx and matmul.onnx
//   soak      that inference alone, with a new session per graph per cycle
//   sessions  create and free an identity session
//   failures  every run-level failure, then inference, on one shared session
//   runs      inference and name lookups on one shared session
//   threads   8 threads load onnxruntime at the same moment through their first
//             session_create, then run <cycles> inferences each on one session
//
// soak, sessions and runs avoid paths an older shim mishandled, so it can run
// them as a leak-detection control. Growth is printed after a warm-up, in
// total and over the second half: private memory everywhere, and on glibc
// the exact malloc heap. ORT allocations never reach the IRIS allocator report.
//
// Exit 0 pass, 3 failed check, 2 usage, 77 onnxruntime unavailable.
#include "iris_runtime.h"
#include "onnx_shim.h"
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef _WIN32
#include <windows.h>
#include <psapi.h>
#else
#include <unistd.h>
#endif
#if defined(__GLIBC__)
#include <malloc.h>
#endif
#ifndef _WIN32
#include <pthread.h>
#endif
#include <stdatomic.h>

#define CHECK(c)                                                                 \
    do {                                                                         \
        if (!(c)) {                                                              \
            fprintf(stderr, "CHECK failed %s:%d: %s\n", __FILE__, __LINE__, #c); \
            exit(3);                                                             \
        }                                                                        \
    } while (0)

static char identity[1024], add_const[1024], matmul[1024], corrupt[1024];

static int64_t private_bytes(void) {
#ifdef _WIN32
    PROCESS_MEMORY_COUNTERS_EX pmc;
    if (GetProcessMemoryInfo(GetCurrentProcess(), (PROCESS_MEMORY_COUNTERS*)&pmc, sizeof(pmc)))
        return (int64_t)pmc.PrivateUsage;
    return 0;
#else
    long pages = 0, resident = 0;
    FILE* f = fopen("/proc/self/statm", "r");
    if (!f) return 0;
    if (fscanf(f, "%ld %ld", &pages, &resident) != 2) resident = 0;
    fclose(f);
    return (int64_t)resident * (int64_t)sysconf(_SC_PAGESIZE);
#endif
}

// Bytes currently allocated through glibc malloc in the whole process,
// onnxruntime included. Exact, unlike resident memory. -1 elsewhere.
static int64_t heap_bytes(void) {
#if defined(__GLIBC__) && (__GLIBC__ > 2 || __GLIBC_MINOR__ >= 33)
    struct mallinfo2 mi = mallinfo2();
    return (int64_t)(mi.uordblks + mi.hblkhd);
#else
    return -1;
#endif
}

// Values 0..numel-1, as the stdlib ONNX test uses.
static IrisTensor* ramp(int32_t ndim, const int64_t* shape) {
    IrisTensor* t = iris_tensor_alloc(ndim, shape);
    for (int64_t i = 0; i < t->numel; ++i) t->data[i] = (float)i;
    return t;
}

// Poison the out-parameters so the test sees whether the shim resets them.
static int run(void* s, IrisTensor** in, size_t n, IrisTensor*** out, size_t* nout) {
    *out = (IrisTensor**)(intptr_t)0x10;
    *nout = 99;
    return iris_onnx_session_run(s, in, n, out, nout);
}

static void expect_fail(void* s, IrisTensor** in, size_t n) {
    IrisTensor** out;
    size_t nout;
    CHECK(run(s, in, n, &out, &nout) == -1);
    CHECK(out == NULL);
    CHECK(nout == 0);
    free(out); // what iris_mlrt_run_single does after a failed run
}

static void free_outputs(IrisTensor** out, size_t n) {
    for (size_t i = 0; i < n; ++i) iris_tensor_free(out[i]);
    free(out);
}

static void expect_name(int64_t h, int input, int64_t idx, const char* want) {
    const char* got = input ? iris_onnx_get_input_name(h, idx) : iris_onnx_get_output_name(h, idx);
    CHECK(got && strcmp(got, want) == 0);
    if (*want) iris_free_bytes((void*)got);
}

// Successful inference on all three graphs with a 2x3 ramp input.
static void success_cycle(void) {
    const int64_t shape[2] = {2, 3};
    IrisTensor* in = ramp(2, shape);
    IrisTensor** out;
    size_t nout;

    void* s = iris_onnx_session_create(identity);
    CHECK(s);
    int64_t h = (int64_t)(intptr_t)s;
    CHECK(iris_onnx_get_input_count(h) == 1 && iris_onnx_get_output_count(h) == 1);
    expect_name(h, 1, 0, "input");
    expect_name(h, 0, 0, "output");
    CHECK(run(s, &in, 1, &out, &nout) == 0 && nout == 1);
    CHECK(out[0]->ndim == 2 && out[0]->shape[0] == 2 && out[0]->shape[1] == 3);
    for (int i = 0; i < 6; ++i) CHECK(out[0]->data[i] == (float)i);
    free_outputs(out, nout);
    iris_onnx_session_free(s);

    s = iris_onnx_session_create(add_const);
    CHECK(s);
    CHECK(run(s, &in, 1, &out, &nout) == 0 && nout == 1);
    for (int i = 0; i < 6; ++i) CHECK(out[0]->data[i] == (float)i + 2.0f);
    free_outputs(out, nout);
    iris_onnx_session_free(s);

    // [0,1,2] and [3,4,5] times the row-major 3x4 matrix 0..11.
    s = iris_onnx_session_create(matmul);
    CHECK(s);
    CHECK(run(s, &in, 1, &out, &nout) == 0 && nout == 1);
    CHECK(out[0]->ndim == 2 && out[0]->shape[0] == 2 && out[0]->shape[1] == 4);
    for (int j = 0; j < 4; ++j) {
        CHECK(out[0]->data[j] == 20.0f + 3.0f * (float)j);
        CHECK(out[0]->data[j + 4] == 56.0f + 12.0f * (float)j);
    }
    free_outputs(out, nout);
    iris_onnx_session_free(s);

    iris_tensor_free(in);
}

// Every run-level failure on an identity session, then success on it.
static void run_failures(void* s) {
    int64_t h = (int64_t)(intptr_t)s;
    const int64_t good_shape[2] = {2, 3}, wrong_shape[2] = {3, 2}, flat_shape[1] = {6};
    IrisTensor* good = ramp(2, good_shape);
    IrisTensor* wrong = ramp(2, wrong_shape);
    IrisTensor* flat = ramp(1, flat_shape);
    IrisTensor* two[2] = {good, good};
    IrisTensor* missing[1] = {NULL};
    IrisTensor** out;
    size_t nout;

    CHECK(run(NULL, &good, 1, &out, &nout) == -1 && out == NULL && nout == 0);
    expect_fail(s, two, 2);     // more inputs than the graph takes
    expect_fail(s, missing, 1); // conversion failure upstream leaves NULL
    expect_fail(s, &wrong, 1);  // ORT rejects the shape in Run
    expect_fail(s, &flat, 1);   // ORT rejects the rank in Run
    expect_fail(s, NULL, 0);    // required input not supplied
    expect_name(h, 1, 1, "");
    expect_name(h, 1, -1, "");
    expect_name(h, 0, 7, "");

    // The same session still works after all of that.
    CHECK(run(s, &good, 1, &out, &nout) == 0 && nout == 1);
    for (int i = 0; i < 6; ++i) CHECK(out[0]->data[i] == (float)i);
    free_outputs(out, nout);

    iris_tensor_free(good);
    iris_tensor_free(wrong);
    iris_tensor_free(flat);
}

// Every failure path, including failed loads, then success_cycle.
static void check_cycle(void) {
    CHECK(iris_onnx_session_create(NULL) == NULL);
    CHECK(iris_onnx_session_create("") == NULL);
    CHECK(iris_onnx_session_create("no-such-model.onnx") == NULL);
    CHECK(iris_onnx_session_create(corrupt) == NULL);
    void* s = iris_onnx_session_create(identity);
    CHECK(s);
    run_failures(s);
    iris_onnx_session_free(s);
    success_cycle();
}

// Isolating modes. Creating sessions settles onnxruntime's own state more
// slowly, so the strict leak bounds use the modes on one shared session.
static void sessions_cycle(void) {
    void* s = iris_onnx_session_create(identity);
    CHECK(s);
    iris_onnx_session_free(s);
}

static void* shared_session;
static void failures_cycle(void) { run_failures(shared_session); }
static void runs_cycle(void) {
    const int64_t shape[2] = {2, 3};
    IrisTensor* in = ramp(2, shape);
    IrisTensor** out;
    size_t nout;
    int64_t h = (int64_t)(intptr_t)shared_session;
    expect_name(h, 1, 0, "input");
    expect_name(h, 0, 0, "output");
    CHECK(run(shared_session, &in, 1, &out, &nout) == 0 && nout == 1);
    for (int i = 0; i < 6; ++i) CHECK(out[0]->data[i] == (float)i);
    free_outputs(out, nout);
    iris_tensor_free(in);
}

// threads mode. Round one releases every thread at once into its first
// session_create, so onnxruntime is first loaded from several threads at the
// same moment; each must get a working session. Round two runs inference
// concurrently on one shared session. Runs before anything else loads ORT.
enum { race_threads = 8 };
static atomic_int race_go, race_round;
static long race_iterations;

static void race_infer(void* s) {
    const int64_t shape[2] = {2, 3};
    IrisTensor* in = ramp(2, shape);
    IrisTensor** out;
    size_t nout;
    CHECK(run(s, &in, 1, &out, &nout) == 0 && nout == 1);
    for (int i = 0; i < 6; ++i) CHECK(out[0]->data[i] == (float)i);
    free_outputs(out, nout);
    iris_tensor_free(in);
}

static void race_worker(void) {
    while (!atomic_load(&race_go)) {
    }
    if (atomic_load(&race_round) == 1) {
        void* own = iris_onnx_session_create(identity);
        CHECK(own); // NULL here means a thread saw the load as failed
        race_infer(own);
        iris_onnx_session_free(own);
    } else {
        for (long i = 0; i < race_iterations; ++i) race_infer(shared_session);
    }
}

#ifdef _WIN32
static DWORD WINAPI race_entry(LPVOID arg) {
    (void)arg;
    race_worker();
    return 0;
}
#else
static void* race_entry(void* arg) {
    (void)arg;
    race_worker();
    return NULL;
}
#endif

static void race_round_run(int round) {
    atomic_store(&race_go, 0);
    atomic_store(&race_round, round);
#ifdef _WIN32
    HANDLE threads[race_threads];
    for (int t = 0; t < race_threads; ++t) CHECK(threads[t] = CreateThread(NULL, 0, race_entry, NULL, 0, NULL));
    atomic_store(&race_go, 1);
    WaitForMultipleObjects(race_threads, threads, TRUE, INFINITE);
    for (int t = 0; t < race_threads; ++t) CloseHandle(threads[t]);
#else
    pthread_t threads[race_threads];
    for (int t = 0; t < race_threads; ++t) CHECK(pthread_create(&threads[t], NULL, race_entry, NULL) == 0);
    atomic_store(&race_go, 1);
    for (int t = 0; t < race_threads; ++t) pthread_join(threads[t], NULL);
#endif
}

static int threads_mode(long cycles) {
    race_iterations = cycles;
    // As spawn and par_for do before starting threads: the IRIS allocator
    // takes its unlocked fast path until told that threads exist.
    iris_runtime_enable_mt();
    race_round_run(1);
    shared_session = iris_onnx_session_create(identity);
    CHECK(shared_session);
    race_round_run(2);
    iris_onnx_session_free(shared_session);
    shared_session = NULL;
    printf("mode=threads threads=%d first_load_sessions=%d shared_runs=%ld\n", race_threads, race_threads,
           (long)race_threads * cycles);
    return 0;
}

int main(int argc, char** argv) {
    static const struct { const char* name; void (*cycle)(void); } modes[] = {
        {"check", check_cycle}, {"soak", success_cycle}, {"sessions", sessions_cycle},
        {"failures", failures_cycle}, {"runs", runs_cycle}};
    void (*cycle)(void) = NULL;
    for (size_t m = 0; argc == 5 && m < sizeof modes / sizeof modes[0]; ++m)
        if (!strcmp(argv[1], modes[m].name)) cycle = modes[m].cycle;
    int threads = argc == 5 && !strcmp(argv[1], "threads");
    if (!cycle && !threads) {
        fprintf(stderr,
                "usage: runtime_onnx check|soak|sessions|failures|runs|threads <fixtures_dir> <work_dir> <cycles>\n");
        return 2;
    }
    char* end;
    long cycles = strtol(argv[4], &end, 10);
    if (*end || cycles < 1 || cycles > 1000000) return 2;
    snprintf(identity, sizeof identity, "%s/identity.onnx", argv[2]);
    snprintf(add_const, sizeof add_const, "%s/add_const.onnx", argv[2]);
    snprintf(matmul, sizeof matmul, "%s/matmul.onnx", argv[2]);
    snprintf(corrupt, sizeof corrupt, "%s/corrupt.onnx", argv[3]);
    FILE* f = fopen(corrupt, "wb");
    CHECK(f);
    fputs("this is not an ONNX model\n", f);
    fclose(f);
    // Nothing may load onnxruntime before the threads do.
    if (threads) return threads_mode(cycles);

    void* probe = iris_onnx_session_create(identity);
    if (!probe) {
        fprintf(stderr, "onnxruntime unavailable or identity.onnx unreadable\n");
        return 77;
    }
    iris_onnx_session_free(probe);
    if (cycle == runs_cycle || cycle == failures_cycle) {
        shared_session = iris_onnx_session_create(identity);
        CHECK(shared_session);
    }

    // Warm up ORT's arenas, thread pools and logging before measuring.
    long warm = cycles < 20 ? cycles : 20;
    for (long i = 0; i < warm; ++i) cycle();
    int64_t before = private_bytes();
    int64_t heap_before = heap_bytes();
    // A leak keeps growing in the second half; one-time settling does not.
    int64_t mid = before, heap_mid = heap_before;
    for (long i = 1; i <= cycles; ++i) {
        cycle();
        if (i == cycles / 2) {
            mid = private_bytes();
            heap_mid = heap_bytes();
        }
        if (i % 500 == 0 || i == cycles) {
            printf("completed_cycles=%ld\n", i);
            fflush(stdout);
        }
    }
    int64_t after = private_bytes();
    int64_t heap_after = heap_bytes();
    long tail = cycles - cycles / 2;
    printf("mode=%s cycles=%ld private_before=%lld private_after=%lld private_growth_bytes=%lld\n",
           argv[1], cycles, (long long)before, (long long)after, (long long)(after - before));
    printf("tail_cycles=%ld private_tail_growth_bytes=%lld\n", tail, (long long)(after - mid));
    if (heap_before >= 0)
        printf("heap_before=%lld heap_after=%lld heap_growth_bytes=%lld heap_tail_growth_bytes=%lld\n",
               (long long)heap_before, (long long)heap_after, (long long)(heap_after - heap_before),
               (long long)(heap_after - heap_mid));
    // Measured above, before the shared session goes, so it is not counted.
    iris_onnx_session_free(shared_session);
    remove(corrupt);
    return 0;
}
