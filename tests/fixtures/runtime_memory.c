#include "iris_runtime.h"
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

// Workers race the last strong release, weak-handle destruction and upgrades.
// A successful upgrade pins the original list even when its owner exits.
enum { workers = 8, rounds = 256 };
typedef struct {
    IrisAtomic *counter;
    IrisList *lists[rounds];
    IrisWeakRef *observed[rounds], *temporary[rounds];
} Shared;

static void race(int64_t worker, void *arg) {
    Shared *s = arg;
    for (int i = 0; i < rounds; ++i) {
        if ((i + worker) % 16 == 0)
            iris_gc_collect();
        if (worker == i % workers)
            iris_release_kind(s->lists[i], IRIS_RC_LIST);
        if (worker == (i + 1) % workers)
            iris_release_kind(s->temporary[i], IRIS_RC_WEAK_REF);
        IrisOption *opt = iris_weak_ref_upgrade(s->observed[i]);
        iris_retain_kind(opt, IRIS_RC_OPTION);
        if (iris_is_some(opt)) {
            IrisList *pinned = iris_unbox_list(iris_option_unwrap(opt));
            assert(iris_weak_ref_alive(s->observed[i]));
            assert(iris_unbox_i64(iris_list_get(pinned, 0)) == i);
        }
        iris_release_kind(opt, IRIS_RC_OPTION);

        IrisVal *before = iris_atomic_load(s->counter);
        IrisVal *delta = iris_box_i64(1);
        IrisVal *after = iris_atomic_add(s->counter, delta);
        assert(iris_unbox_i64(after) > iris_unbox_i64(before));
        iris_drop_box(before);
        iris_drop_box(delta);
        iris_drop_box(after);
    }
}

static void concurrent_lifetimes(void) {
    Shared s;
    s.counter = iris_atomic_new(iris_box_i64(0));
    iris_retain_kind(s.counter, IRIS_RC_ATOMIC);
    for (int i = 0; i < rounds; ++i) {
        s.lists[i] = iris_list_new();
        iris_retain_kind(s.lists[i], IRIS_RC_LIST);
        iris_list_push(s.lists[i], iris_box_i64(i));
        s.observed[i] = iris_weak_ref_new(s.lists[i]);
        s.temporary[i] = iris_weak_ref_new(s.lists[i]);
        iris_retain_kind(s.observed[i], IRIS_RC_WEAK_REF);
        iris_retain_kind(s.temporary[i], IRIS_RC_WEAK_REF);
    }
    iris_par_for(race, 0, workers, &s);
    for (int i = 0; i < rounds; ++i) {
        assert(!iris_weak_ref_alive(s.observed[i]));
        iris_release_kind(s.observed[i], IRIS_RC_WEAK_REF);
    }
    IrisVal *count = iris_atomic_load(s.counter);
    assert(iris_unbox_i64(count) == workers * rounds);
    iris_drop_box(count);
    iris_release_kind(s.counter, IRIS_RC_ATOMIC);
}

// Exercise queued and inline workers while the submitter also requests
// collection. Count completions separately from the worker pool's scheduling.
static void *group_worker(void *arg) {
    IrisAtomic *count = arg;
    for (int i = 0; i < 64; ++i) {
        IrisList *xs = iris_list_new();
        iris_retain_kind(xs, IRIS_RC_LIST);
        iris_list_push(xs, iris_box_i64(i));
        if (i % 8 == 0)
            iris_gc_collect();
        assert(iris_unbox_i64(iris_list_get(xs, 0)) == i);
        iris_release_kind(xs, IRIS_RC_LIST);
    }
    IrisVal *one = iris_box_i64(1);
    iris_drop_box(iris_atomic_add(count, one));
    iris_drop_box(one);
    return NULL;
}

static void grouped_collection(void) {
    IrisAtomic *count = iris_atomic_new(iris_box_i64(0));
    iris_retain_kind(count, IRIS_RC_ATOMIC);
    for (int batch = 0; batch < 8; ++batch) {
        IrisTaskGroup *group = iris_task_group_new();
        iris_retain_kind(group, IRIS_RC_TASK_GROUP);
        for (int i = 0; i < workers; ++i) {
            iris_task_group_spawn(group, (void *)group_worker, count);
            iris_gc_collect();
        }
        iris_task_group_join(group);
        iris_release_kind(group, IRIS_RC_TASK_GROUP);
        IrisVal *snapshot = iris_atomic_load(count);
        assert(iris_unbox_i64(snapshot) == (batch + 1) * workers);
        iris_drop_box(snapshot);
        iris_gc_collect();
    }
    iris_release_kind(count, IRIS_RC_ATOMIC);
}

// Small objects that one thread makes and another one frees, in both directions
// at once, so that free blocks have to find their way back.
enum { parcels = 20000 };
typedef struct {
    IrisChannel *to[workers];
    IrisVal *shared;
} Traffic;

static void trade(int64_t worker, void *arg) {
    Traffic *t = arg;
    if (worker % 2 == 0) {
        for (int64_t i = 0; i < parcels; ++i) {
            IrisVal *inner = iris_make_variant_1(1, iris_box_i64(i));
            IrisVal *parcel = iris_make_variant_2(2, inner, iris_box_i64(worker));
            iris_retain(parcel);
            iris_chan_send(t->to[worker], parcel); // the channel keeps a reference
            iris_release(parcel);
        }
        return;
    }
    for (int64_t i = 0; i < parcels; ++i) {
        IrisVal *parcel = iris_chan_recv(t->to[worker - 1]);
        IrisVal *inner = iris_extract_variant_field(parcel, 0);
        assert(iris_get_variant_tag(parcel) == 2 && iris_get_variant_tag(inner) == 1);
        assert(iris_unbox_i64(iris_extract_variant_field(inner, 0)) == i);
        iris_release(parcel);
    }
}

// Every thread takes and gives up references to the same few objects.
static void share(int64_t worker, void *arg) {
    Traffic *t = arg;
    IrisVal *mine[16];
    for (int64_t i = 0; i < parcels; ++i) {
        iris_retain(t->shared);
        IrisVal *holder = iris_make_variant_1(3, t->shared);
        iris_retain(holder);
        iris_release(t->shared);
        if (i >= 16)
            iris_release(mine[i % 16]);
        mine[i % 16] = holder;
    }
    for (int i = 0; i < 16; ++i)
        iris_release(mine[i]);
    (void)worker;
}

static void small_objects_between_threads(void) {
    Traffic t;
    for (int i = 0; i < workers; ++i) {
        t.to[i] = iris_chan_new(64);
        iris_retain_kind(t.to[i], IRIS_RC_CHAN);
    }
    t.shared = iris_make_variant_1(9, iris_box_i64(42));
    iris_retain(t.shared);
    for (int round = 0; round < 3; ++round) {
        iris_par_for(trade, 0, workers, &t);
        iris_par_for(share, 0, workers, &t);
        assert(iris_refcount(t.shared) == 1);
        assert(iris_unbox_i64(iris_extract_variant_field(t.shared, 0)) == 42);
    }
    iris_release(t.shared);
    for (int i = 0; i < workers; ++i)
        iris_release_kind(t.to[i], IRIS_RC_CHAN);
}

static void frame_cells(void) {
    int64_t pool = iris_ui_pool_begin();
    void *local = iris_list_new();
    iris_retain_kind(local, IRIS_RC_LIST);
    iris_ui_pool_pause();
    void *detached = iris_list_new();
    iris_retain_kind(detached, IRIS_RC_LIST);
    iris_ui_pool_resume(pool);
    iris_ui_pool_clear_cell(pool, &local);
    iris_ui_pool_clear_cell(pool, &detached);
    assert(!local && detached);
    iris_ui_pool_destroy(pool);
    iris_list_push_i64(detached, 17);
    assert(iris_list_get_i64(detached, 0) == 17);
    iris_release_kind(detached, IRIS_RC_LIST);
}

static void scalar_append_boundaries(void) {
    IrisList *ints = iris_list_new(), *floats = iris_list_new();
    iris_retain_kind(ints, IRIS_RC_LIST);
    iris_retain_kind(floats, IRIS_RC_LIST);
    for (int i = 0; i < 1025; ++i) {
        iris_list_push_i64(ints, -i);
        iris_list_push_f64(floats, i + 0.25);
    }
    // Both arrays have spare capacity. Transactions still need a snapshot.
    iris_transaction_begin();
    iris_list_push_i64(ints, 71);
    iris_list_push_f64(floats, 71.5);
    iris_transaction_begin();
    iris_list_push_i64(ints, 72);
    iris_list_push_f64(floats, 72.5);
    iris_transaction_commit();
    assert(iris_list_get_i64(ints, 1026) == 72);
    assert(iris_list_get_f64(floats, 1026) == 72.5);
    iris_transaction_rollback();
    assert(iris_list_len(ints) == 1025 && iris_list_len(floats) == 1025);
    for (int i = 0; i < 1025; ++i) {
        assert(iris_list_get_i64(ints, i) == -i);
        assert(iris_list_get_f64(floats, i) == i + 0.25);
    }
    iris_list_push_i64(ints, 73);
    iris_list_push_f64(floats, 73.5);
    assert(iris_list_get_i64(ints, 1025) == 73);
    assert(iris_list_get_f64(floats, 1025) == 73.5);
    iris_release_kind(ints, IRIS_RC_LIST);
    iris_release_kind(floats, IRIS_RC_LIST);
}

// Exercise allocation boundaries without attempting a large allocation.
int main(int argc, char **argv) {
    if (argc == 3 && !strcmp(argv[1], "soak")) {
        char *end;
        long cycles = strtol(argv[2], &end, 10);
        if (*end || cycles <= 0 || cycles > 100000)
            return 2;
        for (long i = 1; i <= cycles; ++i) {
            concurrent_lifetimes();
            grouped_collection();
            iris_gc_collect();
            if (i % 100 == 0 || i == cycles) {
                printf("completed_cycles=%ld\n", i);
                fflush(stdout);
            }
        }
        return 0;
    }
    // A positive control for the reporter. This process intentionally
    // exits with one tracked allocation still live.
    if (argc == 2 && !strcmp(argv[1], "leak-control")) {
        iris_alloc_bytes(64);
        return 0;
    }
    if (argc == 2 && !strcmp(argv[1], "bytes")) {
        iris_alloc_bytes(UINT64_MAX);
        return 2;
    }
    IrisList *xs = iris_list_new();
    iris_retain_kind(xs, IRIS_RC_LIST);
    iris_list_push_repeat_i64(xs, 3, 7);
    if (argc == 2 && !strcmp(argv[1], "list")) {
        iris_list_reserve_push_fast(xs, INT64_MAX, 1);
        return 2;
    }
    iris_list_push_repeat_i64(xs, 128, 11);
    assert(iris_list_len(xs) == 131);
    assert(iris_unbox_i64(iris_list_get(xs, 2)) == 7);
    assert(iris_unbox_i64(iris_list_get(xs, 130)) == 11);
    IrisWeakRef *weak = iris_weak_ref_new(xs);
    iris_retain_kind(weak, IRIS_RC_WEAK_REF);
    IrisOption *upgrade = iris_weak_ref_upgrade(weak);
    iris_retain_kind(upgrade, IRIS_RC_OPTION);
    iris_release_kind(xs, IRIS_RC_LIST);
    assert(iris_weak_ref_alive(weak));
    assert(iris_unbox_list(iris_option_unwrap(upgrade)) == xs);
    iris_release_kind(upgrade, IRIS_RC_OPTION);
    assert(!iris_weak_ref_alive(weak));
    iris_release_kind(weak, IRIS_RC_WEAK_REF);

    // Replacing the cell must not invalidate an outstanding load.
    IrisAtomic *cell = iris_atomic_new(iris_box_i64(17));
    iris_retain_kind(cell, IRIS_RC_ATOMIC);
    IrisVal *snapshot = iris_atomic_load(cell);
    iris_atomic_store(cell, iris_box_i64(23));
    iris_release_kind(cell, IRIS_RC_ATOMIC);
    assert(iris_unbox_i64(snapshot) == 17);
    iris_drop_box(snapshot);

    IrisTensor *scalar = iris_tensor_fill(0, NULL, 9);
    IrisTensor *copy = iris_tensor_transpose(scalar, 0, NULL);
    iris_tensor_free(scalar);
    assert(copy->numel == 1 && copy->data[0] == 9);
    iris_tensor_free(copy);
    const int64_t dims[] = {2, 3};
    const int32_t duplicate[] = {0, 0}, invalid[] = {-1, 1}, high[] = {2, 0};
    IrisTensor *matrix = iris_tensor_zeros(2, dims);
    assert(!iris_tensor_transpose(matrix, 2, duplicate));
    assert(!iris_tensor_transpose(matrix, 2, invalid));
    assert(!iris_tensor_transpose(matrix, 2, high));
    iris_tensor_free(matrix);

    const int64_t shape[] = {4096};
    for (int i = 0; i < 100; ++i) {
        assert(iris_tensor_pool_init(16384) == 0);
        IrisTensor *a = iris_tensor_fill(1, shape, 17);
        IrisTensor *temp = iris_tensor_fill(1, shape, 42);
        iris_tensor_free(temp);
        IrisTensor *b = iris_tensor_zeros(1, shape);
        assert(b->data[4095] == 0);
        assert(iris_tensor_pool_destroy() == 0);
        assert(a->data[0] == 17 && a->data[4095] == 17);
        iris_tensor_free(a);
        iris_tensor_free(b);
    }
    scalar_append_boundaries();
    frame_cells();
    concurrent_lifetimes();
    // Repeat with allocations made after the runtime switched to thread-safe mode.
    concurrent_lifetimes();
    grouped_collection();
    small_objects_between_threads();
    return 0;
}
