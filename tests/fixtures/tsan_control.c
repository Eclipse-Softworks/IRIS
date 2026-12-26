// Deliberately racy positive control, compiled only by check_runtime_tsan.sh.
#include <pthread.h>
#include <stdlib.h>

static void *change(void *arg) {
    volatile int *data = arg;
    for (int i = 0; i < 10000; ++i) data[i % 256] = i;
    return NULL;
}

int main(void) {
    int *data = calloc(256, sizeof(int));
    if (!data) return 1;
    pthread_t workers[4];
    for (int i = 0; i < 4; ++i)
        if (pthread_create(&workers[i], NULL, change, data)) return 1;
    for (int i = 0; i < 4; ++i)
        if (pthread_join(workers[i], NULL)) return 1;
    free(data);
    return 0;
}
