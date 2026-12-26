#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
    char* key;
    uint64_t hash;
    int64_t val;
} Entry;

typedef struct {
    Entry* entries;
    size_t cap;
    size_t len;
} StrMap;

static uint64_t fnv1a(const char* s, size_t n) {
    uint64_t h = 14695981039346656037ULL;
    for (size_t i = 0; i < n; i++) {
        h ^= (unsigned char)s[i];
        h *= 1099511628211ULL;
    }
    return h;
}

static void map_init(StrMap* m, size_t cap) {
    m->entries = (Entry*)calloc(cap, sizeof(Entry));
    m->cap = cap;
    m->len = 0;
}

static void map_inc(StrMap* m, const char* key, size_t key_len) {
    if ((m->len + 1) * 10 >= m->cap * 7) {
        size_t new_cap = m->cap * 2;
        Entry* ne = (Entry*)calloc(new_cap, sizeof(Entry));
        size_t mask = new_cap - 1;
        for (size_t i = 0; i < m->cap; i++) {
            if (m->entries[i].key) {
                size_t idx = (size_t)m->entries[i].hash & mask;
                while (ne[idx].key) {
                    idx = (idx + 1) & mask;
                }
                ne[idx] = m->entries[i];
            }
        }
        free(m->entries);
        m->entries = ne;
        m->cap = new_cap;
    }
    uint64_t h = fnv1a(key, key_len);
    size_t mask = m->cap - 1;
    size_t idx = (size_t)h & mask;
    while (m->entries[idx].key) {
        if (m->entries[idx].hash == h && strcmp(m->entries[idx].key, key) == 0) {
            m->entries[idx].val++;
            return;
        }
        idx = (idx + 1) & mask;
    }
    char* dup = (char*)malloc(key_len + 1);
    memcpy(dup, key, key_len + 1);
    m->entries[idx].key = dup;
    m->entries[idx].hash = h;
    m->entries[idx].val = 1;
    m->len++;
}

static int64_t map_get_or0(const StrMap* m, const char* key, size_t key_len) {
    uint64_t h = fnv1a(key, key_len);
    size_t mask = m->cap - 1;
    size_t idx = (size_t)h & mask;
    while (m->entries[idx].key) {
        if (m->entries[idx].hash == h && strcmp(m->entries[idx].key, key) == 0) {
            return m->entries[idx].val;
        }
        idx = (idx + 1) & mask;
    }
    return 0;
}

int main(void) {
    StrMap m;
    map_init(&m, 64);
    char buf[32];
    for (int64_t i = 0; i < 200000; i++) {
        int len = snprintf(buf, sizeof(buf), "k_%lld", (long long)(i % 20000));
        map_inc(&m, buf, (size_t)len);
    }
    int64_t total = 0;
    for (int64_t i = 0; i < 20000; i++) {
        int len = snprintf(buf, sizeof(buf), "k_%lld", (long long)i);
        total += map_get_or0(&m, buf, (size_t)len);
    }
    printf("%lld\n%zu\n", (long long)total, m.len);
    for (size_t i = 0; i < m.cap; i++) {
        free(m.entries[i].key);
    }
    free(m.entries);
    return 0;
}
