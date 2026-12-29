// iris_runtime.c — IRIS Language Runtime Library
//
// Implements all iris_* functions declared in iris_runtime.h.
// Memory model: two tiers.
//   1. Heap values (strings, lists, maps, options, results, channels, ...) are
//      reference-counted; the compiler emits retains at creation and releases
//      at each value's last use (see src/pass/gc_annotate.rs), so transients
//      are freed promptly instead of leaking.
//   2. `ui_frame_pool_*` bulk-free everything allocated while a per-frame pool
//      is active — the sanctioned way for GUI code to reclaim records and
//      other untracked temporaries every frame. Values that must survive a
//      pool are cloned onto the main heap (detached) while the pool is paused.
// Records/tuples are not individually reference-counted; they are reclaimed by
// frame pools or live until process exit.
// Concurrency: real pthreads for spawn, par_for, channels, atomics.

#include "iris_runtime.h"

#define _POSIX_C_SOURCE 200809L
#define _GNU_SOURCE
#define _DARWIN_C_SOURCE

#include <assert.h>
#include <ctype.h>
#include <errno.h>
#include <inttypes.h>
#include <limits.h>
#include <math.h>
#include <signal.h>
#include <stdarg.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

static void iris_list_ensure_boxed(IrisList *l);

#if !defined(_MSC_VER) && INTPTR_MAX == INT64_MAX
_Static_assert(sizeof(size_t) == 8, "expected 64-bit size_t");
_Static_assert(offsetof(IrisList, len) == 8, "IrisList.len offset mismatch");
_Static_assert(offsetof(IrisList, raw_data) == 32,
               "IrisList.raw_data offset mismatch");
_Static_assert(offsetof(IrisList, elem_kind) == 40,
               "IrisList.elem_kind offset mismatch");
_Static_assert(offsetof(IrisVal, i64) == 8, "IrisVal.i64 offset mismatch");
_Static_assert(offsetof(IrisEnum, tag) == 0, "IrisEnum.tag offset mismatch");
_Static_assert(offsetof(IrisEnum, fields) == 8,
               "IrisEnum.fields offset mismatch");
_Static_assert(offsetof(IrisEnum, len) == 16, "IrisEnum.len offset mismatch");
#endif

#include <sys/types.h>

#if defined(_MSC_VER)
#define IRIS_THREAD_LOCAL __declspec(thread)
#elif defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
#define IRIS_THREAD_LOCAL _Thread_local
#else
#define IRIS_THREAD_LOCAL __thread
#endif

/* WASM/WASI: wasi-libc provides standard C + POSIX headers below.
   Socket/terminal headers exist in wasi-libc but the function
   declarations are absent in WASI preview 1 (no networking/termios).
   WASI preview 2 (__wasip2__) has wasi-sockets for networking. */
/* Stub flag: 1 on WASM P1 (no networking), 0 on native/P2 */
#if defined(__wasm__)
#if !defined(__wasip2__)
#define __IRIS_WASM_STUB 1
#endif
#include <dirent.h>
#include <dlfcn.h>
#include <poll.h>
#include <sys/stat.h>
#include <unistd.h>
#ifdef __wasip2__
#include <arpa/inet.h>
#include <netdb.h>
#include <netinet/in.h>
#include <sys/socket.h>
#endif
#elif defined(_WIN32)
#include <conio.h> /* _getch() for read_key */
#include <direct.h>
#include <fcntl.h> /* _O_BINARY */
#include <io.h>
#include <malloc.h>
#include <sys/stat.h>
#include <windows.h>
#include <winhttp.h>
#include <winsock2.h>
#include <ws2tcpip.h>
#else
#include <arpa/inet.h>
#include <dirent.h>
#include <dlfcn.h>
#include <fcntl.h> /* open: the runtime-error report file */
#include <netdb.h>
#include <netinet/in.h>
#include <poll.h>         /* socket readiness for async_readable */
#include <sched.h>        /* sched_yield */
#include <sys/ioctl.h>    /* TIOCGWINSZ for term_rows/cols */
#include <sys/mman.h>     /* mmap: memory for compact nodes */
#include <sys/resource.h> /* RLIMIT_STACK: tell overflow from a bad access */
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <termios.h> /* tcgetattr/tcsetattr for read_key */
#include <unistd.h>
#endif

#ifdef _WIN32
/* Text is UTF-8 everywhere in IRIS, but the narrow functions of Windows take it
 * in the code page of the machine: a file named "né.txt" would be created as
 * "nÃ©.txt". From here on, the names below are the wide functions. */

/* Both answer NULL for NULL, or without memory. The caller frees. */
static wchar_t *win_wide(const char *text) {
  int size = text ? MultiByteToWideChar(CP_UTF8, 0, text, -1, NULL, 0) : 0;
  wchar_t *wide = size ? (wchar_t *)malloc((size_t)size * sizeof *wide) : NULL;
  if (wide)
    MultiByteToWideChar(CP_UTF8, 0, text, -1, wide, size);
  return wide;
}

static char *win_utf8(const wchar_t *wide) {
  int size =
      wide ? WideCharToMultiByte(CP_UTF8, 0, wide, -1, NULL, 0, NULL, NULL) : 0;
  char *text = size ? (char *)malloc((size_t)size) : NULL;
  if (text)
    WideCharToMultiByte(CP_UTF8, 0, wide, -1, text, size, NULL, NULL);
  return text;
}

/* `wide` as UTF-8 in `text`: its length, or 0 when it does not fit. */
static DWORD win_fit(const wchar_t *wide, char *text, size_t size) {
  int n = WideCharToMultiByte(CP_UTF8, 0, wide, -1, text, (int)size, NULL, NULL);
  if (n <= 0 && size > 0)
    text[0] = '\0';
  return n > 0 ? (DWORD)(n - 1) : 0;
}

/* Calls a wide function with one or two texts. */
#define WIN_CALL1(type, failed, a, call)                                       \
  wchar_t *w1 = win_wide(a);                                                   \
  type done = w1 ? (call) : (failed);                                          \
  int error = errno;                                                           \
  DWORD last = GetLastError();                                                 \
  free(w1);                                                                    \
  errno = error;                                                               \
  SetLastError(last);                                                          \
  return done
#define WIN_CALL2(type, failed, a, b, call)                                    \
  wchar_t *w2 = win_wide(b);                                                   \
  wchar_t *w1 = win_wide(a);                                                   \
  type done = w1 && w2 ? (call) : (failed);                                    \
  int error = errno;                                                           \
  DWORD last = GetLastError();                                                 \
  free(w1);                                                                    \
  free(w2);                                                                    \
  errno = error;                                                               \
  SetLastError(last);                                                          \
  return done

static FILE *win_fopen(const char *path, const char *mode) {
  WIN_CALL2(FILE *, NULL, path, mode, _wfopen(w1, w2));
}
static FILE *win_popen(const char *command, const char *mode) {
  WIN_CALL2(FILE *, NULL, command, mode, _wpopen(w1, w2));
}
static int win_system(const char *command) {
  WIN_CALL1(int, -1, command, _wsystem(w1));
}
static int win_remove(const char *path) {
  WIN_CALL1(int, -1, path, _wremove(w1));
}
static int win_rename(const char *from, const char *to) {
  WIN_CALL2(int, -1, from, to, _wrename(w1, w2));
}
static int win_mkdir(const char *path) {
  WIN_CALL1(int, -1, path, _wmkdir(w1));
}
static DWORD win_attributes(const char *path) {
  WIN_CALL1(DWORD, INVALID_FILE_ATTRIBUTES, path, GetFileAttributesW(w1));
}
static BOOL win_move(const char *from, const char *to, DWORD flags) {
  WIN_CALL2(BOOL, FALSE, from, to, MoveFileExW(w1, w2, flags));
}
static HMODULE win_library(const char *path, HANDLE unused, DWORD flags) {
  (void)unused;
  WIN_CALL1(HMODULE, NULL, path, LoadLibraryExW(w1, NULL, flags));
}
static DWORD win_on_path(const char *name, const char *extension) {
  WIN_CALL2(DWORD, 0, name, extension, SearchPathW(NULL, w1, w2, 0, NULL, NULL));
}
static HANDLE win_find(const char *pattern, WIN32_FIND_DATAW *found) {
  WIN_CALL1(HANDLE, INVALID_HANDLE_VALUE, pattern, FindFirstFileW(w1, found));
}
static char *win_getcwd(char *text, int size) {
  wchar_t wide[4096];
  return _wgetcwd(wide, 4096) && win_fit(wide, text, (size_t)size) ? text : NULL;
}
static DWORD win_module_file(HMODULE module, char *text, DWORD size) {
  wchar_t wide[4096];
  DWORD n = GetModuleFileNameW(module, wide, 4096);
  return n > 0 && n < 4096 ? win_fit(wide, text, size) : 0;
}
static DWORD win_full_path(const char *path, DWORD size, char *text) {
  wchar_t full[4096], *wide = win_wide(path);
  DWORD n = wide ? GetFullPathNameW(wide, 4096, full, NULL) : 0;
  free(wide);
  return n > 0 && n < 4096 ? win_fit(full, text, size) : 0;
}

/* The answer of `getenv` stays valid, so each value read is kept, once. */
static char *win_getenv(const char *name) {
  typedef struct Kept {
    struct Kept *next;
    char *text;
  } Kept;
  static Kept *kept = NULL;
  static SRWLOCK lock = SRWLOCK_INIT;
  wchar_t *key = win_wide(name), *wide = NULL;
  DWORD size = 0, n = 0;
  SetLastError(ERROR_SUCCESS);
  while (key && (n = GetEnvironmentVariableW(key, wide, size)) > size) {
    free(wide);
    size = n;
    wide = (wchar_t *)malloc((size_t)size * sizeof *wide);
    if (!wide)
      break;
  }
  int found = key && (n > 0 || GetLastError() == ERROR_SUCCESS);
  free(key);
  char *text = !found ? NULL : wide && n > 0 ? win_utf8(wide) : _strdup("");
  free(wide);
  if (!text)
    return NULL;
  AcquireSRWLockExclusive(&lock);
  Kept *old = kept;
  while (old && strcmp(old->text, text) != 0)
    old = old->next;
  if (old) {
    free(text);
    text = old->text;
  } else if ((old = (Kept *)malloc(sizeof *old)) != NULL) {
    old->text = text;
    old->next = kept;
    kept = old;
  }
  ReleaseSRWLockExclusive(&lock);
  return text;
}

/* 0 when done. The C library drops a variable set to "": Windows keeps it. */
static int win_putenv(const char *name, const char *value) {
  WIN_CALL2(int, -1, name, value,
            _wputenv_s(w1, w2) == 0 && SetEnvironmentVariableW(w1, w2) ? 0
                                                                       : -1);
}

/* A console shows UTF-8 only when asked to; it is put back at the end. */
static UINT win_console_page = 0;
static void win_console_end(void) { SetConsoleOutputCP(win_console_page); }
static void win_console_start(void) {
  DWORD mode;
  if (!GetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), &mode) &&
      !GetConsoleMode(GetStdHandle(STD_ERROR_HANDLE), &mode))
    return;
  win_console_page = GetConsoleOutputCP();
  if (win_console_page != CP_UTF8 && SetConsoleOutputCP(CP_UTF8))
    atexit(win_console_end);
}

/* A line typed into the console, as UTF-8 with its line end: "" at the end of
 * the input. NULL when the input is no console. With `hidden`, the console does
 * not show it. */
static char *win_console_line(int hidden) {
  HANDLE in = GetStdHandle(STD_INPUT_HANDLE);
  DWORD mode, n = 0;
  if (!GetConsoleMode(in, &mode))
    return NULL;
  if (hidden)
    SetConsoleMode(in, (mode | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT) &
                           ~(DWORD)ENABLE_ECHO_INPUT);
  size_t cap = 512, len = 0;
  wchar_t *wide = (wchar_t *)malloc((cap + 1) * sizeof *wide);
  while (wide && (len == 0 || wide[len - 1] != L'\n') &&
         ReadConsoleW(in, wide + len, (DWORD)(cap - len), &n, NULL) && n > 0) {
    len += n;
    if (len == cap) {
      wchar_t *grown =
          (wchar_t *)realloc(wide, (cap * 2 + 1) * sizeof *wide);
      if (!grown)
        break;
      wide = grown;
      cap *= 2;
    }
  }
  if (hidden)
    SetConsoleMode(in, mode);
  if (!wide)
    return NULL;
  if (len > 0 && wide[0] == 0x1A) /* Ctrl+Z ends the input */
    len = 0;
  wide[len] = 0;
  char *text = win_utf8(wide);
  free(wide);
  return text;
}

/* Whether the output takes escape codes: a file and a pipe do, as on other
 * systems, and a console from Windows 10 on, once it is asked to. */
static int win_takes_escapes(void) {
  HANDLE out = GetStdHandle(STD_OUTPUT_HANDLE);
  DWORD mode;
  if (!GetConsoleMode(out, &mode) || (mode & 4))
    return 1; /* 4: ENABLE_VIRTUAL_TERMINAL_PROCESSING */
  fflush(stdout);
  return SetConsoleMode(out, mode | ENABLE_PROCESSED_OUTPUT | 4) != 0;
}

/* The arguments as they were typed. The C library gives them in the code page
 * of the machine, and replaces "*.txt" with the names of files. */
static void win_arguments(int *argc, char ***argv) {
  const wchar_t *line = GetCommandLineW();
  const wchar_t *c = line;
  while (*c && *c < 0x80 && *c != L'*' && *c != L'?')
    c++;
  if (!*c)
    return;
  typedef LPWSTR *(WINAPI * Split)(LPCWSTR, int *);
  HMODULE shell = LoadLibraryW(L"shell32.dll");
  Split split =
      shell ? (Split)(void *)GetProcAddress(shell, "CommandLineToArgvW") : NULL;
  int count = 0;
  LPWSTR *wide = split ? split(line, &count) : NULL;
  char **own = wide ? (char **)calloc((size_t)count + 1, sizeof *own) : NULL;
  for (int i = 0; own && i < count; i++)
    own[i] = win_utf8(wide[i]);
  if (wide)
    LocalFree(wide);
  if (own) {
    *argc = count;
    *argv = own;
  }
}

#define fopen win_fopen
#define _popen win_popen
#define system win_system
#define remove win_remove
#define rename win_rename
#define _mkdir win_mkdir
#define _getcwd win_getcwd
#define getenv win_getenv
#define _putenv_s win_putenv
#define GetFileAttributesA win_attributes
#define MoveFileExA win_move
#define LoadLibraryExA win_library
#define LoadLibraryA(path) win_library(path, NULL, 0)
#define GetModuleFileNameA win_module_file
#endif

// ---------------------------------------------------------------------------
// Internal memory helpers
// ---------------------------------------------------------------------------

// Internal sandbox state/tracking helpers (implemented in the sandbox section)
static void iris_sandbox_require_url_network(const char *url);
static int iris_sandbox_has_host_rules(void);
static void iris_sandbox_require_network_enabled(void);
static void iris_sandbox_require_ffi_enabled(void);
static void iris_sandbox_require_open_slot(void);
static void iris_sandbox_track_file_open(FILE *f, const char *path,
                                         int is_write);
static void iris_sandbox_track_file_close(FILE *f);
static void iris_sandbox_require_file_handle_write(FILE *f, int64_t bytes);
static void iris_sandbox_require_file_handle_read(FILE *f);
static void iris_sandbox_require_conn_open(const char *host);
static void iris_sandbox_track_conn_open(int64_t fd);
static void iris_sandbox_track_conn_close(int64_t fd);
static void iris_sandbox_verify_accepted_peer(int64_t fd);

// Inline allocation header + 64-shard membership set. Every xmalloc/xcalloc/
// xrealloc payload is preceded by an IrisAllocHeader storing refcount, kind,
// size, weak-ref list, and optional native record destructor — eliminating the
// 3 global hash tables (ds_slots, rc_table, native_drop_slots) and their
// per-op global mutex contention.
//
// Safety invariant: foreign C strings, static string literals, and list-chunk
// arena IrisVals are NOT in alloc_shards, so alloc_shard_contains(ptr) is
// checked before reading ((IrisAllocHeader *)ptr) - 1.

typedef char iris_static_assert_irisval_abi
    [(sizeof(IrisVal) == 16 && offsetof(IrisVal, i64) == 8) ? 1 : -1];

#if defined(_MSC_VER)
#include <intrin.h>
static inline int64_t iris_atom_load_i64(const volatile int64_t *p) {
  return _InterlockedCompareExchange64((volatile LONG64 *)p, 0, 0);
}
static inline void iris_atom_store_i64(volatile int64_t *p, int64_t v) {
  _InterlockedExchange64((volatile LONG64 *)p, v);
}
static inline int64_t iris_atom_add_i64(volatile int64_t *p, int64_t d) {
  return _InterlockedExchangeAdd64((volatile LONG64 *)p, d);
}
#else
static inline int64_t iris_atom_load_i64(const int64_t *p) {
  return __atomic_load_n(p, __ATOMIC_ACQUIRE);
}
static inline void iris_atom_store_i64(int64_t *p, int64_t v) {
  __atomic_store_n(p, v, __ATOMIC_RELEASE);
}
static inline int64_t iris_atom_add_i64(int64_t *p, int64_t d) {
  return __atomic_fetch_add(p, d, __ATOMIC_ACQ_REL);
}
#endif

/* A small flag that says which of two fields is in use. Whoever reads it sees
 * the field that was filled in before it was set. */
#if defined(_MSC_VER)
#define IRIS_READ_FLAG(p) (*(const volatile uint8_t *)(p))
#define IRIS_SET_FLAG(p, v)                                                    \
  do {                                                                         \
    _ReadWriteBarrier();                                                       \
    *(volatile uint8_t *)(p) = (uint8_t)(v);                                   \
  } while (0)
#else
#define IRIS_READ_FLAG(p) __atomic_load_n((p), __ATOMIC_ACQUIRE)
#define IRIS_SET_FLAG(p, v) __atomic_store_n((p), (v), __ATOMIC_RELEASE)
#endif

/* A pointer that another thread may put in place meanwhile: whoever reads it
 * sees what was written behind it before. And a field of an object's header
 * that several owners may write; each value is valid on its own. */
#if defined(_MSC_VER)
#define IRIS_READ_PTR(p) (*(p))
#define IRIS_SET_PTR(p, v)                                                     \
  do {                                                                         \
    _ReadWriteBarrier();                                                       \
    *(p) = (v);                                                                \
  } while (0)
#define HDR_READ(field) (field)
#define HDR_SET(field, v) ((field) = (v))
#else
#define IRIS_READ_PTR(p) __atomic_load_n((p), __ATOMIC_ACQUIRE)
#define IRIS_SET_PTR(p, v) __atomic_store_n((p), (v), __ATOMIC_RELEASE)
#define HDR_READ(field) __atomic_load_n(&(field), __ATOMIC_RELAXED)
#define HDR_SET(field, v) __atomic_store_n(&(field), (v), __ATOMIC_RELAXED)
#endif

/* 16 bytes in front of every payload keep it aligned: with 32-bit pointers
 * (wasm32) the fields alone take 36. */
#if defined(_MSC_VER)
#define IRIS_ALIGN16 __declspec(align(16))
#else
#define IRIS_ALIGN16 __attribute__((aligned(16)))
#endif

typedef struct IrisAllocHeader {
  IRIS_ALIGN16 int64_t rc;
  int64_t scan_count;
  size_t bytes;
  IrisNativeDropFn drop_fn;
  IrisWeakRef *weak_refs;
  int16_t kind;
  uint8_t slab_cls;
  uint8_t hdr_pad;
  uint8_t color;
  uint8_t buffered;
  uint8_t immortal;
  uint8_t tracked_rc;
} IrisAllocHeader;

typedef char
    iris_static_assert_hdr_align[(sizeof(IrisAllocHeader) % 16 == 0) ? 1 : -1];

static inline IrisAllocHeader *iris_hdr(void *ptr) {
  return ((IrisAllocHeader *)ptr) - 1;
}

#define ALLOC_SHARDS 64
#define DS_TOMBSTONE ((void *)(uintptr_t)1)

typedef struct {
  pthread_mutex_t mu;
  void **slots;
  size_t cap;
  size_t used;
  size_t live;
} IrisAllocShard;

static IrisAllocShard alloc_shards[ALLOC_SHARDS];
static pthread_mutex_t alloc_shards_init_mu = PTHREAD_MUTEX_INITIALIZER;
static int64_t alloc_shards_ready = 0;
/* Locks are skipped until a program starts a thread. The runtime inside the
 * compiler serves the interpreter's threads, which it does not start itself. */
#ifdef IRIS_HOST_THREADS
static int64_t g_iris_mt_active = 1;
#else
static int64_t g_iris_mt_active = 0;
#endif
void iris_runtime_enable_mt(void) { iris_atom_store_i64(&g_iris_mt_active, 1); }
static inline int iris_mt_active(void) {
  return iris_atom_load_i64(&g_iris_mt_active) != 0;
}
int64_t iris_tx_global_depth = 0;
int64_t iris_stack_warn_limit = 0;

static inline void shard_lock(IrisAllocShard *s) {
  if (iris_mt_active())
    pthread_mutex_lock(&s->mu);
}
static inline void shard_unlock(IrisAllocShard *s) {
  if (iris_mt_active())
    pthread_mutex_unlock(&s->mu);
}

#if !defined(__wasm__)
#define IRIS_SLAB_CLASSES 8
#define IRIS_SLAB_PAGE_SIZE ((size_t)65536u)
#define IRIS_SLAB_PAGE_MAGIC 0x4952534Cu

typedef struct {
  uint32_t magic;
  uint16_t cls;
  uint16_t stride;
  uintptr_t reserved;
} IrisSlabPageHdr;

static const size_t iris_slab_sizes[IRIS_SLAB_CLASSES] = {16, 32, 48,  64,
                                                          80, 96, 112, 128};
/* Free blocks, while the program has one thread. */
static void *g_slab_freelist[IRIS_SLAB_CLASSES];
/* The pages by address. A page stays until the program ends, so finding one
 * needs no lock. An outgrown table stays too: a thread may still be reading it. */
typedef struct IrisSlabTable {
  struct IrisSlabTable *outgrown;
  size_t cap;
  uintptr_t slots[];
} IrisSlabTable;
static IrisSlabTable *g_slab_table = NULL;
static size_t g_slab_pages_live = 0;
static IrisSlabPageHdr **g_slab_list = NULL;
static size_t g_slab_list_len = 0;
static size_t g_slab_list_cap = 0;
/* For changes to the table, the list and the bundles of free blocks. */
static pthread_mutex_t g_slab_mu = PTHREAD_MUTEX_INITIALIZER;

static inline void slab_lock(void) {
  if (iris_mt_active())
    pthread_mutex_lock(&g_slab_mu);
}
static inline void slab_unlock(void) {
  if (iris_mt_active())
    pthread_mutex_unlock(&g_slab_mu);
}

static inline int slab_any(void) { return IRIS_READ_PTR(&g_slab_table) != NULL; }

static inline size_t slab_page_slot(const IrisSlabTable *t, uintptr_t base) {
  uint64_t h = (uint64_t)(base >> 16) * 0x9E3779B97F4A7C15ULL;
  return (size_t)(h >> 32) & (t->cap - 1);
}

static inline int slab_page_contains(uintptr_t base) {
  const IrisSlabTable *t = IRIS_READ_PTR(&g_slab_table);
  if (!t)
    return 0;
  for (size_t at = slab_page_slot(t, base);; at = (at + 1) & (t->cap - 1)) {
    uintptr_t page = IRIS_READ_PTR(&t->slots[at]);
    if (page == base)
      return 1;
    if (!page)
      return 0;
  }
}

/* The caller holds the lock. 0 without memory for it. */
static int slab_register_page(IrisSlabPageHdr *page) {
  IrisSlabTable *t = g_slab_table;
  if (!t || (g_slab_pages_live + 1) * 2 > t->cap) {
    size_t cap = t ? t->cap * 2u : 256u;
    IrisSlabTable *grown = (IrisSlabTable *)calloc(
        1, sizeof(IrisSlabTable) + cap * sizeof(uintptr_t));
    if (!grown)
      return 0;
    grown->outgrown = t;
    grown->cap = cap;
    for (size_t i = 0; t && i < t->cap; i++) {
      if (!t->slots[i])
        continue;
      size_t at = slab_page_slot(grown, t->slots[i]);
      while (grown->slots[at])
        at = (at + 1) & (cap - 1);
      grown->slots[at] = t->slots[i];
    }
    IRIS_SET_PTR(&g_slab_table, grown);
    t = grown;
  }
  if (g_slab_list_len >= g_slab_list_cap) {
    size_t nc = g_slab_list_cap == 0 ? 64u : g_slab_list_cap * 2u;
    IrisSlabPageHdr **nl = (IrisSlabPageHdr **)realloc(
        g_slab_list, nc * sizeof(IrisSlabPageHdr *));
    if (!nl)
      return 0;
    g_slab_list = nl;
    g_slab_list_cap = nc;
  }
  g_slab_list[g_slab_list_len++] = page;
  g_slab_pages_live++;
  size_t at = slab_page_slot(t, (uintptr_t)page);
  while (t->slots[at])
    at = (at + 1) & (t->cap - 1);
  IRIS_SET_PTR(&t->slots[at], (uintptr_t)page);
  return 1;
}

static inline int slab_offset_valid(uint16_t cls, size_t rel) {
  switch (cls) {
  case 0:
    return (rel & 63u) == sizeof(IrisAllocHeader);
  case 1:
    return (rel % 80u) == sizeof(IrisAllocHeader);
  case 2:
    return (rel % 96u) == sizeof(IrisAllocHeader);
  case 3:
    return (rel % 112u) == sizeof(IrisAllocHeader);
  case 4:
    return (rel & 127u) == sizeof(IrisAllocHeader);
  case 5:
    return (rel % 144u) == sizeof(IrisAllocHeader);
  case 6:
    return (rel % 160u) == sizeof(IrisAllocHeader);
  case 7:
    return (rel % 176u) == sizeof(IrisAllocHeader);
  default:
    return 0;
  }
}

static inline IrisAllocHeader *slab_lookup_hdr(const void *ptr) {
  uintptr_t addr = (uintptr_t)ptr;
  if ((addr & 15u) != 0)
    return NULL;
  uintptr_t base = addr & ~(IRIS_SLAB_PAGE_SIZE - 1u);
  if (!slab_page_contains(base))
    return NULL;
  const IrisSlabPageHdr *ph = (const IrisSlabPageHdr *)base;
  if (ph->magic != IRIS_SLAB_PAGE_MAGIC || ph->cls >= IRIS_SLAB_CLASSES)
    return NULL;
  uintptr_t start = base + sizeof(IrisSlabPageHdr);
  if (addr < start + sizeof(IrisAllocHeader))
    return NULL;
  if (!slab_offset_valid(ph->cls, (size_t)(addr - start)))
    return NULL;
  IrisAllocHeader *hdr = (IrisAllocHeader *)(addr - sizeof(IrisAllocHeader));
  return HDR_READ(hdr->slab_cls) == (uint8_t)(ph->cls + 1) ? hdr : NULL;
}

#define SLAB_NEXT(block) (*(void **)((IrisAllocHeader *)(block) + 1))

/* A new page, cut into free blocks of one size: the first of their chain. */
static void *slab_new_page(size_t cls) {
  void *raw = NULL;
#if defined(_WIN32)
  raw = VirtualAlloc(NULL, IRIS_SLAB_PAGE_SIZE, MEM_COMMIT | MEM_RESERVE,
                     PAGE_READWRITE);
#else
  if (posix_memalign(&raw, IRIS_SLAB_PAGE_SIZE, IRIS_SLAB_PAGE_SIZE) != 0)
    raw = NULL;
#endif
  if (!raw)
    return NULL;
  IrisSlabPageHdr *ph = (IrisSlabPageHdr *)raw;
  size_t stride = sizeof(IrisAllocHeader) + iris_slab_sizes[cls];
  ph->magic = IRIS_SLAB_PAGE_MAGIC;
  ph->cls = (uint16_t)cls;
  ph->stride = (uint16_t)stride;
  ph->reserved = 0;
  char *p = (char *)raw + sizeof(IrisSlabPageHdr);
  char *end = (char *)raw + IRIS_SLAB_PAGE_SIZE;
  void *head = NULL;
  while (p + stride <= end) {
    IrisAllocHeader *hdr = (IrisAllocHeader *)p;
    hdr->slab_cls = 0;
    *(void **)(hdr + 1) = head;
    head = (void *)hdr;
    p += stride;
  }
  slab_lock();
  int kept = slab_register_page(ph);
  slab_unlock();
  if (kept)
    return head;
#if defined(_WIN32)
  VirtualFree(raw, 0, MEM_RELEASE);
#else
  free(raw);
#endif
  return NULL;
}

static inline int slab_class_for_size(size_t n) {
  if (n == 0)
    return 0;
  return (int)((n - 1u) >> 4);
}
#endif

static inline void ensure_alloc_shards(void) {
  if (iris_atom_load_i64(&alloc_shards_ready) != 0)
    return;
  pthread_mutex_lock(&alloc_shards_init_mu);
  if (iris_atom_load_i64(&alloc_shards_ready) == 0) {
    for (size_t i = 0; i < ALLOC_SHARDS; i++) {
      pthread_mutex_init(&alloc_shards[i].mu, NULL);
      alloc_shards[i].slots = NULL;
      alloc_shards[i].cap = 0;
      alloc_shards[i].used = 0;
      alloc_shards[i].live = 0;
    }
    iris_atom_store_i64(&alloc_shards_ready, 1);
  }
  pthread_mutex_unlock(&alloc_shards_init_mu);
}

static inline size_t alloc_shard_idx(const void *ptr) {
  return (((uintptr_t)ptr >> 6) ^ ((uintptr_t)ptr >> 13)) & (ALLOC_SHARDS - 1);
}

/* Raw allocation diagnostics (atomic across shards). */
static int64_t g_raw_allocs = 0;
static int64_t g_raw_frees = 0;
static int64_t g_raw_bytes_live = 0;
static int64_t g_raw_bytes_peak = 0;
static int64_t g_tasks_live = 0;

/* RC statistics (atomic). */
static int64_t gc_total_allocated = 0;
static int64_t gc_total_freed = 0;
static int64_t gc_cycles_collected = 0;
static int64_t gc_weak_refs_invalidated = 0;
static int64_t gc_rc_live = 0;
static int64_t gc_auto_threshold = 10000;
/* Count jobs from publication through their last release, including jobs run
 * inline by a waiting receiver. While nonzero, another thread can mutate or
 * free an object between the cycle collector's lookup and its graph walk. */
static int64_t gc_parallel_work = 0;
static pthread_mutex_t gc_cycle_mu = PTHREAD_MUTEX_INITIALIZER;

/* Publication and the collector's idle check must be ordered by the same
 * mutex. Never hold this lock while running a job or waiting for a worker. */
static void gc_begin_parallel_work(void) {
  pthread_mutex_lock(&gc_cycle_mu);
  iris_atom_add_i64(&gc_parallel_work, 1);
  pthread_mutex_unlock(&gc_cycle_mu);
}

static int gc_begin_collection(void) {
  if (iris_atom_load_i64(&gc_parallel_work) != 0)
    return 0;
  pthread_mutex_lock(&gc_cycle_mu);
  if (iris_atom_load_i64(&gc_parallel_work) != 0) {
    pthread_mutex_unlock(&gc_cycle_mu);
    return 0;
  }
  return 1;
}

static void rc_deep_free_by_kind(void *ptr, int32_t kind);
static IRIS_THREAD_LOCAL void (*g_tape_cleanup_hook)(void) = NULL;
// Publish cleanup callbacks during static initialization. Allocation can
// happen simultaneously on any worker, including before its first GC cycle.
static void (*const g_gc_collect_hook)(void) = iris_gc_collect;
static void (*const g_rc_deep_free_hook)(void *, int32_t) = rc_deep_free_by_kind;

static void update_raw_bytes_peak(int64_t cur) {
  int64_t peak = iris_atom_load_i64(&g_raw_bytes_peak);
  while (cur > peak) {
#if defined(_MSC_VER)
    int64_t prev = _InterlockedCompareExchange64(
        (volatile LONG64 *)&g_raw_bytes_peak, cur, peak);
    if (prev == peak)
      break;
    peak = prev;
#else
    if (__atomic_compare_exchange_n(&g_raw_bytes_peak, &peak, cur, 1,
                                    __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE))
      break;
#endif
  }
}

/* What a thread keeps to itself once the program has several: free blocks of
 * the pool, and counts that are not in the program's yet. Shared, every
 * allocation of every thread would wait for one lock and a few counters.
 *
 * Blocks move between threads in bundles, so that what one thread frees serves
 * another that only allocates. */
#if defined(__wasm__) || defined(_MSC_VER)
#define IRIS_THREAD_MEM 0
#else
#define IRIS_THREAD_MEM 1
#endif

#if IRIS_THREAD_MEM
#define IRIS_BUNDLE_BLOCKS 256u
#define IRIS_COUNT_BATCH 256
#define SLAB_NEXT_BUNDLE(block) (((void **)((IrisAllocHeader *)(block) + 1))[1])

typedef struct {
  void *free_blocks[IRIS_SLAB_CLASSES];
  void *spare[IRIS_SLAB_CLASSES];    /* a full bundle, or NULL */
  uint32_t blocks[IRIS_SLAB_CLASSES]; /* about how many `free_blocks` has */
  int64_t allocs, frees, bytes;
  int64_t counted, uncounted; /* objects with a reference count: new, gone */
} IrisThreadMem;

static IRIS_THREAD_LOCAL IrisThreadMem *iris_own_mem = NULL;
static void *g_slab_bundles[IRIS_SLAB_CLASSES];
static pthread_key_t iris_mem_key;
static pthread_once_t iris_mem_once = PTHREAD_ONCE_INIT;

static void mem_publish_counts(IrisThreadMem *own) {
  if (own->allocs)
    iris_atom_add_i64(&g_raw_allocs, own->allocs);
  if (own->frees)
    iris_atom_add_i64(&g_raw_frees, own->frees);
  if (own->bytes) {
    int64_t live = iris_atom_add_i64(&g_raw_bytes_live, own->bytes) + own->bytes;
    if (own->bytes > 0)
      update_raw_bytes_peak(live);
  }
  if (own->counted)
    iris_atom_add_i64(&gc_total_allocated, own->counted);
  if (own->uncounted)
    iris_atom_add_i64(&gc_total_freed, own->uncounted);
  if (own->counted != own->uncounted)
    iris_atom_add_i64(&gc_rc_live, own->counted - own->uncounted);
  own->allocs = own->frees = own->bytes = own->counted = own->uncounted = 0;
}

static void slab_publish_bundle(size_t cls, void *blocks) {
  if (!blocks)
    return;
  slab_lock();
  SLAB_NEXT_BUNDLE(blocks) = g_slab_bundles[cls];
  g_slab_bundles[cls] = blocks;
  slab_unlock();
}

static void node_pool_end(void);

/* Runs on a thread that ends. A destructor that runs after this one and still
 * frees something gets a new record, and this function is called again. */
static void mem_thread_ends(void *mem) {
  IrisThreadMem *own = (IrisThreadMem *)mem;
  iris_own_mem = NULL;
  mem_publish_counts(own);
  for (size_t cls = 0; cls < IRIS_SLAB_CLASSES; cls++) {
    slab_publish_bundle(cls, own->free_blocks[cls]);
    slab_publish_bundle(cls, own->spare[cls]);
  }
  free(own);
  node_pool_end();
}

static int iris_mem_key_made = 0;
static void mem_key_init(void) {
  iris_mem_key_made = pthread_key_create(&iris_mem_key, mem_thread_ends) == 0;
}

static IrisThreadMem *mem_own_new(void) {
  pthread_once(&iris_mem_once, mem_key_init);
  IrisThreadMem *own = (IrisThreadMem *)calloc(1, sizeof(IrisThreadMem));
  if (own && pthread_setspecific(iris_mem_key, own) != 0) {
    free(own);
    own = NULL;
  }
  iris_own_mem = own;
  return own;
}

/* This thread's record, or NULL without memory for one. */
static inline IrisThreadMem *mem_own(void) {
  IrisThreadMem *own = iris_own_mem;
  return own ? own : mem_own_new();
}

/* Free blocks for a thread that has none left. */
static void *slab_get_bundle(size_t cls) {
  slab_lock();
  void *blocks = g_slab_bundles[cls];
  if (blocks) {
    g_slab_bundles[cls] = SLAB_NEXT_BUNDLE(blocks);
  } else { /* those from the time before the second thread */
    blocks = g_slab_freelist[cls];
    g_slab_freelist[cls] = NULL;
  }
  slab_unlock();
  return blocks ? blocks : slab_new_page(cls);
}

static IrisAllocHeader *slab_take_own(IrisThreadMem *own, size_t cls) {
  void *block = own->free_blocks[cls];
  if (!block) {
    block = own->spare[cls];
    own->spare[cls] = NULL;
    if (!block)
      block = slab_get_bundle(cls);
    if (!block)
      return NULL;
    own->blocks[cls] = IRIS_BUNDLE_BLOCKS;
  }
  own->free_blocks[cls] = SLAB_NEXT(block);
  if (own->blocks[cls])
    own->blocks[cls]--;
  return (IrisAllocHeader *)block;
}

static void slab_give_own(IrisThreadMem *own, size_t cls, void *block) {
  if (own->blocks[cls] >= IRIS_BUNDLE_BLOCKS) {
    slab_publish_bundle(cls, own->spare[cls]);
    own->spare[cls] = own->free_blocks[cls];
    own->free_blocks[cls] = NULL;
    own->blocks[cls] = 0;
  }
  SLAB_NEXT(block) = own->free_blocks[cls];
  own->free_blocks[cls] = block;
  own->blocks[cls]++;
}
#endif

/* Adds this thread's counts to the program's: before they are read, and when a
 * job is done. */
static void mem_settle_counts(void) {
#if IRIS_THREAD_MEM
  if (iris_own_mem)
    mem_publish_counts(iris_own_mem);
#endif
}

/* One allocation more (+1), or less (-1), or another size (0). */
static inline void mem_count(int dir, int64_t bytes) {
  if (!iris_mt_active()) {
    if (dir > 0)
      g_raw_allocs++;
    else if (dir < 0)
      g_raw_frees++;
    int64_t live = (g_raw_bytes_live += bytes);
    if (live > g_raw_bytes_peak)
      g_raw_bytes_peak = live;
    return;
  }
#if IRIS_THREAD_MEM
  IrisThreadMem *own = mem_own();
  if (own) {
    if (dir > 0)
      own->allocs++;
    else if (dir < 0)
      own->frees++;
    own->bytes += bytes;
    if (own->allocs + own->frees >= IRIS_COUNT_BATCH || own->bytes > 65536)
      mem_publish_counts(own);
    return;
  }
#endif
  if (dir > 0)
    iris_atom_add_i64(&g_raw_allocs, 1);
  else if (dir < 0)
    iris_atom_add_i64(&g_raw_frees, 1);
  int64_t live = iris_atom_add_i64(&g_raw_bytes_live, bytes) + bytes;
  if (bytes > 0)
    update_raw_bytes_peak(live);
}

static void iris_gc_cycle_collect_impl(void);

/* One more object with a reference count. After every `gc_auto_threshold` of
 * them, a look for circles of objects that nothing else refers to. */
static inline void gc_count_new(void) {
  static int64_t next_look; /* with one thread: when to look again */
  int64_t before, now;
  if (!iris_mt_active()) {
    gc_rc_live++;
    if (++gc_total_allocated < next_look)
      return;
    int first = next_look == 0;
    next_look = gc_auto_threshold > 0
                    ? (gc_total_allocated / gc_auto_threshold + 1) *
                          gc_auto_threshold
                    : INT64_MAX;
    if (!first && gc_auto_threshold > 0)
      iris_gc_cycle_collect_impl();
    return;
  } else {
#if IRIS_THREAD_MEM
    IrisThreadMem *own = mem_own();
    if (own) {
      if (++own->counted < IRIS_COUNT_BATCH)
        return;
      int64_t some = own->counted;
      before = iris_atom_load_i64(&gc_total_allocated);
      mem_publish_counts(own);
      now = before + some;
    } else
#endif
    {
      before = iris_atom_add_i64(&gc_total_allocated, 1);
      now = before + 1;
      iris_atom_add_i64(&gc_rc_live, 1);
    }
  }
  if (gc_auto_threshold > 0 &&
      before / gc_auto_threshold != now / gc_auto_threshold)
    iris_gc_cycle_collect_impl();
}

static inline void gc_count_gone(void) {
  if (!iris_mt_active()) {
    gc_total_freed++;
    gc_rc_live--;
    return;
  }
#if IRIS_THREAD_MEM
  IrisThreadMem *own = mem_own();
  if (own) {
    if (++own->uncounted >= IRIS_COUNT_BATCH)
      mem_publish_counts(own);
    return;
  }
#endif
  iris_atom_add_i64(&gc_total_freed, 1);
  iris_atom_add_i64(&gc_rc_live, -1);
}

/* Allocation-site counters. Codegen sets the site before each instrumented
 * allocation; zero means an instrumented or runtime-internal allocation. */
#define ALLOC_SITE_SLOTS 64
static IRIS_THREAD_LOCAL int64_t iris_alloc_site = 0;
static pthread_mutex_t alloc_sites_mu = PTHREAD_MUTEX_INITIALIZER;
static int g_want_alloc_sites = -1;
static struct {
  int64_t site;
  int64_t count;
  int64_t bytes;
} alloc_sites[ALLOC_SITE_SLOTS];

static void alloc_site_record(size_t bytes) {
  if (iris_alloc_site == 0)
    return;
  if (g_want_alloc_sites < 0) {
    const char *lc = getenv("IRIS_LEAK_CHECK");
    const char *mr = getenv("IRIS_MEM_REPORT");
    g_want_alloc_sites =
        ((lc && lc[0] && lc[0] != '0') || (mr && mr[0] && mr[0] != '0')) ? 1
                                                                         : 0;
  }
  if (!g_want_alloc_sites)
    return;
  pthread_mutex_lock(&alloc_sites_mu);
  int slot = -1;
  for (int i = 0; i < ALLOC_SITE_SLOTS; i++) {
    if (alloc_sites[i].site == iris_alloc_site) {
      slot = i;
      break;
    }
    if (slot < 0 && alloc_sites[i].site == 0)
      slot = i;
  }
  if (slot >= 0) {
    alloc_sites[slot].site = iris_alloc_site;
    alloc_sites[slot].count++;
    alloc_sites[slot].bytes += (int64_t)bytes;
  }
  pthread_mutex_unlock(&alloc_sites_mu);
}

void iris_set_alloc_site(int64_t site) { iris_alloc_site = site; }

static size_t ds_hash(const void *ptr, size_t cap) {
  uint64_t v = (uint64_t)(uintptr_t)ptr >> 4;
  v *= 0x9E3779B97F4A7C15ULL;
  return (size_t)(v >> 32) & (cap - 1);
}

static void shard_rehash_locked(IrisAllocShard *s, size_t cap) {
  void **slots = (void **)calloc(cap, sizeof(void *));
  if (!slots)
    return;
  for (size_t i = 0; i < s->cap; i++) {
    void *p = s->slots[i];
    if (!p || p == DS_TOMBSTONE)
      continue;
    size_t h = ds_hash(p, cap);
    while (slots[h])
      h = (h + 1) & (cap - 1);
    slots[h] = p;
  }
  free(s->slots);
  s->slots = slots;
  s->cap = cap;
  s->used = s->live;
}

static void shard_add_locked(IrisAllocShard *s, void *ptr) {
  if (s->cap == 0 || (s->used + 1) * 2 > s->cap) {
    size_t cap =
        s->cap == 0 ? 128 : ((s->live + 1) * 4 > s->cap ? s->cap * 2 : s->cap);
    shard_rehash_locked(s, cap);
    if (!s->slots)
      return;
  }
  size_t h = ds_hash(ptr, s->cap);
  size_t reuse = (size_t)-1;
  while (s->slots[h]) {
    if (s->slots[h] == ptr)
      return;
    if (s->slots[h] == DS_TOMBSTONE && reuse == (size_t)-1)
      reuse = h;
    h = (h + 1) & (s->cap - 1);
  }
  if (reuse != (size_t)-1) {
    s->slots[reuse] = ptr;
  } else {
    s->slots[h] = ptr;
    s->used++;
  }
  s->live++;
}

static int shard_contains_locked(const IrisAllocShard *s, const void *ptr) {
  if (s->cap == 0)
    return 0;
  size_t h = ds_hash(ptr, s->cap);
  while (s->slots[h]) {
    if (s->slots[h] == ptr)
      return 1;
    h = (h + 1) & (s->cap - 1);
  }
  return 0;
}

static int shard_remove_locked(IrisAllocShard *s, const void *ptr) {
  if (s->cap == 0)
    return 0;
  size_t h = ds_hash(ptr, s->cap);
  while (s->slots[h]) {
    if (s->slots[h] == ptr) {
      s->slots[h] = DS_TOMBSTONE;
      s->live--;
      return 1;
    }
    h = (h + 1) & (s->cap - 1);
  }
  return 0;
}

static int ds_contains(void *ptr) {
  if (!ptr || (uintptr_t)ptr <= (uintptr_t)0xFFFF)
    return 0;
#if !defined(__wasm__)
  if (slab_any() && slab_lookup_hdr(ptr))
    return 1;
#endif
  ensure_alloc_shards();
  IrisAllocShard *s = &alloc_shards[alloc_shard_idx(ptr)];
  shard_lock(s);
  int found = shard_contains_locked(s, ptr);
  shard_unlock(s);
  return found;
}
/* A program error (failed assert, panic, out-of-bounds index, overflow):
 * flush what the program printed and exit with 101. abort() reported every
 * such error as a crash -- 0xC0000409 on Windows, SIGABRT elsewhere --
 * and lost buffered output. _Exit skips atexit handlers, which must not run
 * over half-updated state. IRIS_PANIC_ABORT=1 restores abort() so a
 * debugger stops at the failure. */
#ifdef _MSC_VER
__declspec(noreturn)
#else
__attribute__((noreturn))
#endif
static void iris_fatal(void) {
  fflush(stdout);
  fflush(stderr);
#if defined(__wasm__)
  abort();
#else
  const char *want_abort = getenv("IRIS_PANIC_ABORT");
  if (want_abort && want_abort[0] && want_abort[0] != '0')
    abort();
  _Exit(101);
#endif
}

/* Where the program is. Generated code stores its file-name table on entry
 * to each function that can fail, and the position -- file index << 44 |
 * line << 20 | column -- before each operation that can fail and each call,
 * so a runtime error names the line that failed: or, for a failure inside a
 * standard-library function, the line that called it.
 *
 * The position is per thread: each function asks for its thread's slot on
 * entry (`iris_loc_slot`) and writes through it, so a `par for` worker that
 * fails reports its own line, not the one another worker wrote last. An
 * error is reported on the thread that failed, which reads its own. */
const char *const *iris_loc_files = NULL;
static IRIS_THREAD_LOCAL int64_t iris_loc = 0;

int64_t *iris_loc_slot(void) { return &iris_loc; }

/* Where to write a runtime error instead of stderr: `iris run` sets
 * IRIS_ERROR_FILE, and renders the error with the source line once the
 * program has exited. Read once at start-up, so the fault handlers need not
 * call getenv. */
static const char *iris_error_file = NULL;

/* String building without stdio or the heap, so the stack-overflow and
 * fault handlers can use it too. */
static size_t iris_put(char *buf, size_t at, size_t cap, const char *s) {
  while (s && *s && at + 1 < cap)
    buf[at++] = *s++;
  buf[at] = '\0';
  return at;
}

static size_t iris_put_u64(char *buf, size_t at, size_t cap, uint64_t v) {
  char digits[24];
  int n = 0;
  do {
    digits[n++] = (char)('0' + v % 10);
    v /= 10;
  } while (v && n < 24);
  while (n > 0 && at + 1 < cap)
    buf[at++] = digits[--n];
  buf[at] = '\0';
  return at;
}

/* The report the driver parses back (parse_runtime_report in
 * src/codegen/build.rs), in the interpreter's format:
 *   error[E0403]: index 5 is out of bounds for length 3
 *    --> main.iris:4:5                                                  */
static size_t iris_format_report(char *buf, size_t cap, const char *code,
                                 const char *msg, int with_loc) {
  size_t n = 0;
  n = iris_put(buf, n, cap, "error[");
  n = iris_put(buf, n, cap, code);
  n = iris_put(buf, n, cap, "]: ");
  n = iris_put(buf, n, cap, msg);
  n = iris_put(buf, n, cap, "\n");
  if (with_loc && iris_loc_files && iris_loc > 0) {
    n = iris_put(buf, n, cap, " --> ");
    n = iris_put(buf, n, cap, iris_loc_files[iris_loc >> 44]);
    n = iris_put(buf, n, cap, ":");
    n = iris_put_u64(buf, n, cap, (uint64_t)((iris_loc >> 20) & 0xFFFFFF));
    n = iris_put(buf, n, cap, ":");
    n = iris_put_u64(buf, n, cap, (uint64_t)(iris_loc & 0xFFFFF));
    n = iris_put(buf, n, cap, "\n");
  }
  return n;
}

/* To the report file if the driver asked for one, else to stderr. */
static void iris_emit_report(const char *buf, size_t n) {
#if defined(_WIN32)
  DWORD written = 0;
  if (iris_error_file) {
    static wchar_t wide[4096]; /* the stack may be used up */
    MultiByteToWideChar(CP_UTF8, 0, iris_error_file, -1, wide, 4096);
    HANDLE h = CreateFileW(wide, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS,
                           FILE_ATTRIBUTE_NORMAL, NULL);
    if (h != INVALID_HANDLE_VALUE) {
      WriteFile(h, buf, (DWORD)n, &written, NULL);
      CloseHandle(h);
      return;
    }
  }
  WriteFile(GetStdHandle(STD_ERROR_HANDLE), buf, (DWORD)n, &written, NULL);
#elif defined(__wasm__)
  (void)iris_error_file;
  fwrite(buf, 1, n, stderr);
#else
  if (iris_error_file) {
    int fd = open(iris_error_file, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd >= 0) {
      ssize_t ignored = write(fd, buf, n);
      (void)ignored;
      close(fd);
      return;
    }
  }
  ssize_t ignored = write(2, buf, n);
  (void)ignored;
#endif
}

/* Run before a runtime error stops the program (not from the fault
 * handlers): a `--pgo-generate` build writes its profile here, so a run that
 * fails still counts. */
static void (*iris_error_exit_hook)(void) = NULL;

/* The trap this thread's runtime errors return to, if code embedding IRIS
 * pushed one. */
static IRIS_THREAD_LOCAL IrisErrorTrap *iris_current_trap = NULL;

/* What `handle { .. } with { .. }` installs. Frames are linked from the
 * innermost out and counted: a suspended task keeps those it installed, and
 * a thread those in force where it was started. */
typedef struct {
  const char *effect_name;
  void *fn;
  int32_t has_resume;
  IrisVal *closure; /* what `fn` gets last: the arm's variables, or NULL */
} IrisHandlerArm;

typedef struct IrisHandlerFrame {
  int64_t refs;
  struct IrisHandlerFrame *outer;
  int64_t count;
  int64_t capacity;
  IrisHandlerArm arms[];
} IrisHandlerFrame;

/* The handlers in force on this thread, innermost first. */
static IRIS_THREAD_LOCAL IrisHandlerFrame *iris_handlers = NULL;

static void iris_handlers_keep(IrisHandlerFrame *frame) {
  if (frame)
    iris_atom_add_i64(&frame->refs, 1);
}

static void iris_handlers_drop(IrisHandlerFrame *frame) {
  while (frame && iris_atom_add_i64(&frame->refs, -1) == 1) {
    IrisHandlerFrame *outer = frame->outer;
    for (int64_t a = 0; a < frame->count; a++)
      if (frame->arms[a].closure)
        iris_release(frame->arms[a].closure);
    free(frame);
    frame = outer;
  }
}

static void iris_handlers_set(IrisHandlerFrame *frame) {
  IrisHandlerFrame *before = iris_handlers;
  iris_handlers_keep(frame);
  iris_handlers = frame;
  iris_handlers_drop(before);
}

/* Values being freed on this thread: see `rc_free_object`. */
typedef struct {
  void *ptr;
  IrisAllocHeader *shdr;
  int32_t kind;
} IrisLateFree;
static IRIS_THREAD_LOCAL struct {
  int depth;
  IrisLateFree *late;
  size_t waiting, room;
} rc_freeing;

void iris_error_trap_push(IrisErrorTrap *trap) {
  trap->freeing = rc_freeing.depth;
  trap->handlers = iris_handlers;
  trap->prev = iris_current_trap;
  trap->message[0] = '\0';
  iris_current_trap = trap;
}

void iris_error_trap_pop(IrisErrorTrap *trap) {
  if (iris_current_trap == trap)
    iris_current_trap = trap->prev;
}

static void iris_report_and_exit(const char *code, const char *msg,
                                 int with_loc) {
  /* The threads whose error is ending the program: the first is reported. */
  static int64_t failing = 0;
  static IRIS_THREAD_LOCAL int reporting = 0;
  char buf[4096];
#if IRIS_ERROR_TRAPS
  if (iris_current_trap) {
    IrisErrorTrap *trap = iris_current_trap;
    iris_current_trap = trap->prev;
    iris_handlers_set((IrisHandlerFrame *)trap->handlers);
    rc_freeing.depth = trap->freeing;
    size_t n = iris_format_report(trap->message, sizeof trap->message, code,
                                  msg, with_loc);
    while (n > 0 && trap->message[n - 1] == '\n')
      trap->message[--n] = '\0';
    longjmp(trap->jump, 1);
  }
#endif
  if (!reporting && iris_atom_add_i64(&failing, 1) != 0)
    for (;;)
      iris_sleep_ms(1000);
  reporting = 1;
  fflush(stdout);
  fflush(stderr);
  iris_emit_report(buf,
                   iris_format_report(buf, sizeof buf, code, msg, with_loc));
  if (iris_error_exit_hook) {
    void (*hook)(void) = iris_error_exit_hook;
    iris_error_exit_hook = NULL;
    hook();
  }
  iris_fatal();
}

/* ── Profile-guided optimisation: block counters ──────────────────────────
 * A `--pgo-generate` build counts each block's executions, one counter array
 * per function, and registers the arrays at start-up. At exit they are added
 * to the profile file -- `IRIS_PROFILE_FILE`, else `iris.profile` -- whose
 * lines are `function:block:count`, so several runs accumulate.
 * `--pgo-use` reads it back. */
typedef struct {
  const char *fn;
  const char *const *labels;
  int64_t *counts;
  int64_t n;
} IrisProfFn;

static IrisProfFn *iris_prof_fns = NULL;
static int64_t iris_prof_len = 0, iris_prof_cap = 0;

typedef struct {
  char *key; /* "function:block" */
  uint64_t count;
} IrisProfLine;

static void iris_profile_write(void) {
  if (iris_prof_len == 0)
    return;
  const char *path = getenv("IRIS_PROFILE_FILE");
  if (!path || !*path)
    path = "iris.profile";

  IrisProfLine *lines = NULL;
  int64_t nlines = 0, cap = 0;
  FILE *in = fopen(path, "rb");
  if (in) {
    char row[4096];
    while (fgets(row, sizeof row, in)) {
      size_t len = strlen(row);
      while (len && (row[len - 1] == '\n' || row[len - 1] == '\r'))
        row[--len] = '\0';
      char *colon = strrchr(row, ':');
      if (!colon || colon == row || row[0] == '#')
        continue;
      *colon = '\0';
      if (nlines == cap) {
        cap = cap ? cap * 2 : 256;
        lines =
            (IrisProfLine *)realloc(lines, sizeof(IrisProfLine) * (size_t)cap);
        if (!lines) {
          fclose(in);
          return;
        }
      }
      lines[nlines].key = strdup(row);
      lines[nlines].count = strtoull(colon + 1, NULL, 10);
      nlines++;
    }
    fclose(in);
  }
  for (int64_t f = 0; f < iris_prof_len; f++) {
    IrisProfFn *fn = &iris_prof_fns[f];
    for (int64_t b = 0; b < fn->n; b++) {
      char key[1024];
      snprintf(key, sizeof key, "%s:%s", fn->fn, fn->labels[b]);
      uint64_t c = (uint64_t)fn->counts[b];
      int64_t at = -1;
      for (int64_t i = 0; i < nlines; i++) {
        if (strcmp(lines[i].key, key) == 0) {
          at = i;
          break;
        }
      }
      if (at >= 0) {
        lines[at].count += c;
        continue;
      }
      if (nlines == cap) {
        cap = cap ? cap * 2 : 256;
        lines =
            (IrisProfLine *)realloc(lines, sizeof(IrisProfLine) * (size_t)cap);
        if (!lines)
          return;
      }
      lines[nlines].key = strdup(key);
      lines[nlines].count = c;
      nlines++;
    }
  }
  /* Write a sibling, then replace the file, so a reader never sees half. */
  char tmp[4096];
  snprintf(tmp, sizeof tmp, "%s.tmp", path);
  FILE *out = fopen(tmp, "wb");
  if (out) {
    fprintf(out, "# IRIS profile: function:block:count\n");
    for (int64_t i = 0; i < nlines; i++)
      fprintf(out, "%s:%llu\n", lines[i].key,
              (unsigned long long)lines[i].count);
    fclose(out);
    remove(path);
    if (rename(tmp, path) != 0)
      remove(tmp);
  }
  for (int64_t i = 0; i < nlines; i++)
    free(lines[i].key);
  free(lines);
  /* Written once: counts already added must not be added again. */
  iris_prof_len = 0;
}

void iris_profile_register(const char *fn, const char *const *labels,
                           int64_t *counts, int64_t n) {
  if (iris_prof_len == iris_prof_cap) {
    iris_prof_cap = iris_prof_cap ? iris_prof_cap * 2 : 64;
    iris_prof_fns = (IrisProfFn *)realloc(
        iris_prof_fns, sizeof(IrisProfFn) * (size_t)iris_prof_cap);
    if (!iris_prof_fns)
      return;
  }
  if (iris_prof_len == 0) {
    atexit(iris_profile_write);
    iris_error_exit_hook = iris_profile_write;
  }
  iris_prof_fns[iris_prof_len].fn = fn;
  iris_prof_fns[iris_prof_len].labels = labels;
  iris_prof_fns[iris_prof_len].counts = counts;
  iris_prof_fns[iris_prof_len].n = n;
  iris_prof_len++;
}

/* Report a runtime error the way the interpreter does, then stop with exit
 * code 101. */
static void iris_runtime_error(const char *code, const char *fmt, ...) {
  char msg[2048];
  va_list ap;
  va_start(ap, fmt);
  vsnprintf(msg, sizeof msg, fmt, ap);
  va_end(ap);
  iris_report_and_exit(code, msg, 1);
}

/* Called by generated code: checked integer arithmetic overflowed. `op` 0 to 4
 * are the operators below, 5 is `abs`, 6 is `pow`; 8 more says that the
 * operands are unsigned. */
void iris_overflow_abort(int32_t op, int64_t a, int64_t b) {
  static const char *names[] = {"addition", "subtraction", "multiplication",
                                "division", "remainder"};
  static const char *syms[] = {"+", "-", "*", "/", "%"};
  char x[24], y[24];
  const char *number = (op & 8) ? "%llu" : "%lld";
  snprintf(x, sizeof x, number, (long long)a);
  snprintf(y, sizeof y, number, (long long)b);
  int32_t i = op & 7;
  if (i == 5)
    iris_runtime_error("E0409", "integer overflow in abs(%s)", x);
  if (i == 6)
    iris_runtime_error("E0409", "integer overflow in pow(%s, %s)", x, y);
  if (i > 4)
    i = 0;
  iris_runtime_error("E0409", "integer overflow in %s (%s %s %s)", names[i], x,
                     syms[i], y);
}

/* Called by generated code: an integer division or remainder by zero. */
void iris_div_zero_abort(void) {
  iris_runtime_error("E0402", "division by zero");
}

/* Scoped frame allocation pool for UI tree/layout/paint lifecycles.
 * Tracks xmalloc/xcalloc/xrealloc objects plus external retains so releasing a
 * dead UI frame frees structs (MakeStruct) and retained buffers cleanly. */
typedef struct {
  void *ptr;
  int32_t kind;
  int64_t delta;
} IrisUiPoolExtSlot;

typedef struct IrisUiPool {
  pthread_mutex_t mu;
  void **ptrs;
  size_t *ptr_bytes;
  size_t ptr_cap;
  size_t ptr_live;
  size_t ptr_used;
  int64_t bytes_live;
  int64_t bytes_peak;
  IrisUiPoolExtSlot *ext;
  size_t ext_cap;
  size_t ext_live;
  size_t ext_used;
  struct IrisUiPool *prev_tls;
  struct IrisUiPool *next_reg;
} IrisUiPool;

static pthread_mutex_t iris_ui_pool_reg_mu = PTHREAD_MUTEX_INITIALIZER;
static IrisUiPool *iris_ui_pool_reg_head = NULL;
static volatile int iris_ui_pool_any = 0;
static IRIS_THREAD_LOCAL IrisUiPool *iris_active_ui_pool = NULL;

static void iris_ui_pool_ptr_rehash_locked(IrisUiPool *p, size_t cap) {
  void **slots = (void **)calloc(cap, sizeof(void *));
  size_t *sizes = (size_t *)calloc(cap, sizeof(size_t));
  if (!slots || !sizes) {
    free(slots);
    free(sizes);
    return;
  }
  for (size_t i = 0; i < p->ptr_cap; i++) {
    void *v = p->ptrs[i];
    if (!v || v == DS_TOMBSTONE)
      continue;
    size_t h = ds_hash(v, cap);
    while (slots[h])
      h = (h + 1) & (cap - 1);
    slots[h] = v;
    sizes[h] = p->ptr_bytes ? p->ptr_bytes[i] : 0;
  }
  free(p->ptrs);
  free(p->ptr_bytes);
  p->ptrs = slots;
  p->ptr_bytes = sizes;
  p->ptr_cap = cap;
  p->ptr_used = p->ptr_live;
}

static void iris_ui_pool_track_alloc(IrisUiPool *p, void *ptr, size_t bytes) {
  if (!p || !ptr)
    return;
  pthread_mutex_lock(&p->mu);
  if (p->ptr_cap == 0 || (p->ptr_used + 1) * 2 > p->ptr_cap) {
    size_t cap = p->ptr_cap == 0
                     ? 512
                     : ((p->ptr_live + 1) * 4 > p->ptr_cap ? p->ptr_cap * 2
                                                           : p->ptr_cap);
    iris_ui_pool_ptr_rehash_locked(p, cap);
    if (!p->ptrs) {
      pthread_mutex_unlock(&p->mu);
      return;
    }
  }
  size_t h = ds_hash(ptr, p->ptr_cap);
  size_t reuse = (size_t)-1;
  while (p->ptrs[h]) {
    if (p->ptrs[h] == ptr) {
      pthread_mutex_unlock(&p->mu);
      return;
    }
    if (p->ptrs[h] == DS_TOMBSTONE && reuse == (size_t)-1)
      reuse = h;
    h = (h + 1) & (p->ptr_cap - 1);
  }
  if (reuse != (size_t)-1) {
    p->ptrs[reuse] = ptr;
    p->ptr_bytes[reuse] = bytes;
  } else {
    p->ptrs[h] = ptr;
    p->ptr_bytes[h] = bytes;
    p->ptr_used++;
  }
  p->ptr_live++;
  p->bytes_live += (int64_t)bytes;
  if (p->bytes_live > p->bytes_peak)
    p->bytes_peak = p->bytes_live;
  pthread_mutex_unlock(&p->mu);
}

static int iris_ui_pool_owns(IrisUiPool *p, void *ptr) {
  if (!p || !ptr || p->ptr_cap == 0)
    return 0;
  pthread_mutex_lock(&p->mu);
  int found = 0;
  if (p->ptr_cap != 0) {
    size_t h = ds_hash(ptr, p->ptr_cap);
    while (p->ptrs[h]) {
      if (p->ptrs[h] == ptr) {
        found = 1;
        break;
      }
      h = (h + 1) & (p->ptr_cap - 1);
    }
  }
  pthread_mutex_unlock(&p->mu);
  return found;
}

static int iris_ui_pool_forget_one(IrisUiPool *p, void *ptr) {
  if (!p || !ptr || p->ptr_cap == 0)
    return 0;
  pthread_mutex_lock(&p->mu);
  int removed = 0;
  if (p->ptr_cap != 0) {
    size_t h = ds_hash(ptr, p->ptr_cap);
    while (p->ptrs[h]) {
      if (p->ptrs[h] == ptr) {
        p->bytes_live -= (int64_t)(p->ptr_bytes ? p->ptr_bytes[h] : 0);
        p->ptrs[h] = DS_TOMBSTONE;
        p->ptr_bytes[h] = 0;
        p->ptr_live--;
        removed = 1;
        break;
      }
      h = (h + 1) & (p->ptr_cap - 1);
    }
  }
  pthread_mutex_unlock(&p->mu);
  return removed;
}

static void iris_ui_pool_forget_any(void *ptr) {
  if (!ptr || !iris_ui_pool_any)
    return;
  pthread_mutex_lock(&iris_ui_pool_reg_mu);
  for (IrisUiPool *p = iris_ui_pool_reg_head; p; p = p->next_reg) {
    if (iris_ui_pool_forget_one(p, ptr))
      break;
  }
  pthread_mutex_unlock(&iris_ui_pool_reg_mu);
}

static void iris_ui_pool_ext_rehash_locked(IrisUiPool *p, size_t cap) {
  IrisUiPoolExtSlot *slots =
      (IrisUiPoolExtSlot *)calloc(cap, sizeof(IrisUiPoolExtSlot));
  if (!slots)
    return;
  for (size_t i = 0; i < p->ext_cap; i++) {
    void *v = p->ext[i].ptr;
    if (!v || v == DS_TOMBSTONE || p->ext[i].delta <= 0)
      continue;
    size_t h = ds_hash(v, cap);
    while (slots[h].ptr)
      h = (h + 1) & (cap - 1);
    slots[h] = p->ext[i];
  }
  free(p->ext);
  p->ext = slots;
  p->ext_cap = cap;
  p->ext_used = p->ext_live;
}

static void iris_ui_pool_ext_add(IrisUiPool *p, void *ptr, int32_t kind,
                                 int64_t delta) {
  if (!p || !ptr || delta <= 0)
    return;
  pthread_mutex_lock(&p->mu);
  if (p->ext_cap == 0 || (p->ext_used + 1) * 2 > p->ext_cap) {
    size_t cap = p->ext_cap == 0
                     ? 256
                     : ((p->ext_live + 1) * 4 > p->ext_cap ? p->ext_cap * 2
                                                           : p->ext_cap);
    iris_ui_pool_ext_rehash_locked(p, cap);
    if (!p->ext) {
      pthread_mutex_unlock(&p->mu);
      return;
    }
  }
  size_t h = ds_hash(ptr, p->ext_cap);
  size_t reuse = (size_t)-1;
  while (p->ext[h].ptr) {
    if (p->ext[h].ptr == ptr) {
      p->ext[h].delta += delta;
      if (kind != 0)
        p->ext[h].kind = kind;
      pthread_mutex_unlock(&p->mu);
      return;
    }
    if (p->ext[h].ptr == DS_TOMBSTONE && reuse == (size_t)-1)
      reuse = h;
    h = (h + 1) & (p->ext_cap - 1);
  }
  size_t idx = (reuse != (size_t)-1) ? reuse : h;
  p->ext[idx].ptr = ptr;
  p->ext[idx].kind = kind;
  p->ext[idx].delta = delta;
  if (reuse == (size_t)-1)
    p->ext_used++;
  p->ext_live++;
  pthread_mutex_unlock(&p->mu);
}

static void iris_ui_pool_ext_sub(IrisUiPool *p, void *ptr) {
  if (!p || !ptr || p->ext_cap == 0)
    return;
  pthread_mutex_lock(&p->mu);
  if (p->ext_cap != 0) {
    size_t h = ds_hash(ptr, p->ext_cap);
    while (p->ext[h].ptr) {
      if (p->ext[h].ptr == ptr) {
        if (p->ext[h].delta > 0) {
          p->ext[h].delta--;
          if (p->ext[h].delta == 0) {
            p->ext[h].ptr = DS_TOMBSTONE;
            p->ext_live--;
          }
        }
        break;
      }
      h = (h + 1) & (p->ext_cap - 1);
    }
  }
  pthread_mutex_unlock(&p->mu);
}

// Readers need the target address to choose the allocator lock. Acquire it
// atomically, then recheck the link under that lock before inspecting the object.
// Only the target's invalidation pass clears a published link.
static inline void *weak_target_load(IrisWeakRef *w) {
  if (!w)
    return NULL;
#if defined(_MSC_VER)
  return _InterlockedCompareExchangePointer(&w->target, NULL, NULL);
#else
  return __atomic_load_n(&w->target, __ATOMIC_ACQUIRE);
#endif
}

static void invalidate_weak_refs_hdr_locked(IrisAllocHeader *hdr) {
  if (!hdr)
    return;
  IrisWeakRef *w = hdr->weak_refs;
  int64_t inv = 0;
  while (w) {
    // A weak-handle destructor may free w immediately after seeing NULL.
    IrisWeakRef *next = w->next_weak;
#if defined(_MSC_VER)
    _InterlockedExchangePointer(&w->target, NULL);
#else
    __atomic_store_n(&w->target, NULL, __ATOMIC_RELEASE);
#endif
    inv++;
    w = next;
  }
  if (inv > 0)
    iris_atom_add_i64(&gc_weak_refs_invalidated, inv);
  hdr->weak_refs = NULL;
}

#if !defined(__wasm__)
/* Puts a block back into the pool: 0 if that has been done already. */
static int slab_free_block(IrisAllocHeader *hdr) {
  uint8_t cls;
  if (!iris_mt_active()) {
    cls = (uint8_t)(hdr->slab_cls - 1u);
    hdr->slab_cls = 0;
    hdr->tracked_rc = 0;
    SLAB_NEXT(hdr) = g_slab_freelist[cls];
    g_slab_freelist[cls] = (void *)hdr;
    return 1;
  }
#if defined(_MSC_VER)
  cls = (uint8_t)_InterlockedExchange8((volatile char *)&hdr->slab_cls, 0);
#else
  cls = __atomic_exchange_n(&hdr->slab_cls, 0, __ATOMIC_ACQ_REL);
#endif
  if (!cls--)
    return 0;
  HDR_SET(hdr->tracked_rc, 0);
#if IRIS_THREAD_MEM
  IrisThreadMem *own = mem_own();
  if (own) {
    slab_give_own(own, cls, hdr);
    return 1;
  }
#endif
  slab_lock();
  SLAB_NEXT(hdr) = g_slab_freelist[cls];
  g_slab_freelist[cls] = (void *)hdr;
  slab_unlock();
  return 1;
}
#endif

/* For the weak references to an object: who adds, removes, follows or clears
 * one holds this lock. The same lock guards an object outside of the pool. */
static inline void object_lock(const void *ptr) {
  if (!iris_mt_active())
    return;
  ensure_alloc_shards();
  pthread_mutex_lock(&alloc_shards[alloc_shard_idx(ptr)].mu);
}
static inline void object_unlock(const void *ptr) {
  if (iris_mt_active())
    pthread_mutex_unlock(&alloc_shards[alloc_shard_idx(ptr)].mu);
}

static void xfree(void *ptr) {
  if (!ptr || (uintptr_t)ptr <= (uintptr_t)0xFFFF)
    return;
  if (iris_ui_pool_any)
    iris_ui_pool_forget_any(ptr);
#if !defined(__wasm__)
  if (slab_any()) {
    IrisAllocHeader *shdr = slab_lookup_hdr(ptr);
    if (shdr) {
      if (IRIS_READ_PTR(&shdr->weak_refs)) {
        object_lock(ptr);
        invalidate_weak_refs_hdr_locked(shdr);
        object_unlock(ptr);
      }
      size_t bytes = shdr->bytes;
      int count_stats = (HDR_READ(shdr->immortal) == 0);
      if (slab_free_block(shdr) && count_stats)
        mem_count(-1, -(int64_t)bytes);
      return;
    }
  }
#endif
  ensure_alloc_shards();
  IrisAllocShard *s = &alloc_shards[alloc_shard_idx(ptr)];
  shard_lock(s);
  int found = shard_remove_locked(s, ptr);
  if (!found) {
    shard_unlock(s);
    return;
  }
  IrisAllocHeader *hdr = iris_hdr(ptr);
  invalidate_weak_refs_hdr_locked(hdr);
  size_t bytes = hdr->bytes;
  int count_stats = (hdr->immortal == 0);
  shard_unlock(s);
  if (count_stats)
    mem_count(-1, -(int64_t)bytes);
  free(hdr);
}

// Keep every payload plus its inline header addressable. Check wide
// counts before narrowing to size_t, including on 32-bit targets.
static size_t allocation_bytes(uint64_t count, size_t width) {
  if (width && count > (PTRDIFF_MAX - sizeof(IrisAllocHeader)) / width) {
    iris_runtime_error("E0409", "integer overflow in allocation size");
    iris_fatal();
  }
  return (size_t)count * width;
}

static void *xmalloc_raw(size_t n, int track_stats, int track_pool) {
  allocation_bytes(n, 1);
#if !defined(__wasm__)
  if (n <= 128u && !(track_pool && iris_active_ui_pool)) {
    int cls = slab_class_for_size(n);
    IrisAllocHeader *hdr = NULL;
    if (!iris_mt_active()) {
      hdr = (IrisAllocHeader *)g_slab_freelist[cls];
      if (!hdr)
        hdr = (IrisAllocHeader *)slab_new_page((size_t)cls);
      if (hdr)
        g_slab_freelist[cls] = SLAB_NEXT(hdr);
    }
#if IRIS_THREAD_MEM
    else {
      IrisThreadMem *own = mem_own();
      if (own)
        hdr = slab_take_own(own, (size_t)cls);
    }
#endif
    if (hdr) {
      memset(hdr, 0, sizeof(*hdr));
      hdr->bytes = n;
      HDR_SET(hdr->slab_cls, (uint8_t)(cls + 1));
      void *p = (void *)(hdr + 1);
      if (track_stats) {
        mem_count(1, (int64_t)n);
        alloc_site_record(n);
      }
      return p;
    }
  }
#endif
  size_t alloc_n = n > 0 ? n : 1;
  IrisAllocHeader *hdr =
      (IrisAllocHeader *)malloc(sizeof(IrisAllocHeader) + alloc_n);
  if (!hdr) {
    fprintf(stderr, "iris: out of memory\n");
    iris_fatal();
  }
  memset(hdr, 0, sizeof(*hdr));
  hdr->bytes = n;
  void *p = (void *)(hdr + 1);
  ensure_alloc_shards();
  IrisAllocShard *s = &alloc_shards[alloc_shard_idx(p)];
  shard_lock(s);
  shard_add_locked(s, p);
  shard_unlock(s);
  if (track_stats) {
    mem_count(1, (int64_t)n);
    alloc_site_record(n);
  }
  if (track_pool && iris_active_ui_pool)
    iris_ui_pool_track_alloc(iris_active_ui_pool, p, n);
  return p;
}

static void *xmalloc(size_t n) { return xmalloc_raw(n, 1, 1); }

static void *xcalloc(size_t n, size_t sz) {
  size_t total = allocation_bytes(n, sz);
  void *p = xmalloc_raw(total, 1, 1);
  if (total > 0)
    memset(p, 0, total);
  return p;
}

static void *xrealloc(void *p, size_t n) {
  allocation_bytes(n, 1);
  if (!p)
    return xmalloc(n);
  if (iris_ui_pool_any)
    iris_ui_pool_forget_any(p);
#if !defined(__wasm__)
  if (slab_any()) {
    IrisAllocHeader *shdr = slab_lookup_hdr(p);
    size_t old_bytes = shdr ? shdr->bytes : 0;
    if (shdr) {
      void *q = xmalloc(n);
      size_t copy_n = old_bytes < n ? old_bytes : n;
      if (copy_n > 0)
        memcpy(q, p, copy_n);
      xfree(p);
      return q;
    }
  }
#endif
  ensure_alloc_shards();
  IrisAllocShard *old_s = &alloc_shards[alloc_shard_idx(p)];
  shard_lock(old_s);
  int found = shard_remove_locked(old_s, p);
  shard_unlock(old_s);
  if (!found)
    return xmalloc(n);

  IrisAllocHeader *old_hdr = iris_hdr(p);
  size_t old_bytes = old_hdr->bytes;
  size_t alloc_n = n > 0 ? n : 1;
  IrisAllocHeader *new_hdr =
      (IrisAllocHeader *)realloc(old_hdr, sizeof(IrisAllocHeader) + alloc_n);
  if (!new_hdr) {
    fprintf(stderr, "iris: out of memory\n");
    iris_fatal();
  }
  new_hdr->bytes = n;
  void *q = (void *)(new_hdr + 1);
  IrisAllocShard *new_s = &alloc_shards[alloc_shard_idx(q)];
  shard_lock(new_s);
  shard_add_locked(new_s, q);
  shard_unlock(new_s);
  mem_count(0, (int64_t)n - (int64_t)old_bytes);
  alloc_site_record(n);
  if (iris_active_ui_pool)
    iris_ui_pool_track_alloc(iris_active_ui_pool, q, n);
  return q;
}

/* ---------------------------------------------------------------------------
 * Nodes of choices that never leave their thread and have one owner
 * (src/codegen/packed_choices.rs finds them).
 *
 * A node has no header and no count, and names other nodes by how far away they
 * are, in 32 bits. So each thread has one range of addresses for them, of which
 * only what is used becomes memory. New nodes are taken one after the other. What
 * a function builds and drops again is freed by going back to where it began. Any
 * other tree that is dropped waits in `drops` until the thread needs more memory;
 * then its nodes are put into lists of free ones. The memory stays with the thread.
 * ------------------------------------------------------------------------- */
#if !defined(__wasm__)
#define NODE_REACH (((size_t)8 << 30) - 65536) /* 2^31 steps of 4 bytes */
#define NODE_MOST 256                          /* bytes in one node */
#define NODE_TAGS 0x7fffff00 /* from here on: a variant without a payload */
#define NODE_GROW_MOST ((size_t)16 << 20)
#if !defined(_WIN32) && !defined(MAP_ANONYMOUS)
#define MAP_ANONYMOUS MAP_ANON
#endif

typedef struct IrisNodeType IrisNodeType;
typedef struct {
  int32_t variant; /* -1 after the last one */
  int32_t at;
  const IrisNodeType *type;
} IrisNodeLink;
struct IrisNodeType {
  int32_t size;
  int32_t only; /* the variant that every node has, or -1: the first byte tells */
  const IrisNodeLink *links;
};
typedef struct {
  char *node;
  const IrisNodeType *type;
} IrisNodeDrop;

typedef struct {
  /* The code of a program uses these four. */
  char *at, *end;  /* where new nodes come from */
  int64_t moves;   /* changes when going back to an earlier `at` or `dropped`
                      would not free what was made since */
  int64_t dropped; /* how many `drops` */
  IrisNodeDrop *drops;
  int64_t drops_room;
  char *base, *ready, *limit; /* the range: its start, and the ends of what is
                                 memory and of all */
  int64_t free_bytes;
  uint32_t free_nodes[NODE_MOST / 4 + 1]; /* by size: the first, as 1 + its place */
} IrisNodePool;

static IRIS_THREAD_LOCAL IrisNodePool *iris_own_nodes = NULL;

static void node_out_of_memory(void) {
  fprintf(stderr, "iris: out of memory\n");
  iris_fatal();
}

static char *node_range(size_t size) {
#ifdef _WIN32
  return (char *)VirtualAlloc(NULL, size, MEM_RESERVE, PAGE_READWRITE);
#else
  int flags = MAP_PRIVATE | MAP_ANONYMOUS;
#ifdef MAP_NORESERVE
  flags |= MAP_NORESERVE;
#endif
  void *p = mmap(NULL, size, PROT_NONE, flags, -1, 0);
  return p == MAP_FAILED ? NULL : (char *)p;
#endif
}

static void node_grow(IrisNodePool *p) {
  size_t have = (size_t)(p->ready - p->base);
  size_t more = have < 65536 ? 65536 : have > NODE_GROW_MOST ? NODE_GROW_MOST : have;
  if (more > (size_t)(p->limit - p->ready))
    more = (size_t)(p->limit - p->ready);
#ifdef _WIN32
  int done = more && VirtualAlloc(p->ready, more, MEM_COMMIT, PAGE_READWRITE);
#else
  int done = more && mprotect(p->ready, more, PROT_READ | PROT_WRITE) == 0;
#endif
  if (!done)
    node_out_of_memory();
  p->ready += more;
}

#if defined(_MSC_VER)
__declspec(noinline)
#else
__attribute__((noinline, cold))
#endif
static IrisNodePool *node_pool_new(void) {
  /* On cache lines of its own: every node of the thread changes it. */
  char *place = (char *)calloc(1, sizeof(IrisNodePool) + 256);
  if (!place)
    node_out_of_memory();
  IrisNodePool *p =
      (IrisNodePool *)(((uintptr_t)place + 128 + sizeof(void *)) & ~(uintptr_t)127);
  ((void **)p)[-1] = place;
  size_t size = NODE_REACH;
  while (!(p->base = node_range(size)) && size > ((size_t)1 << 20))
    size = (size / 2 + 65535) & ~(size_t)65535;
  if (!p->base)
    node_out_of_memory();
  p->at = p->ready = p->base;
  p->limit = p->base + size;
  node_grow(p);
  p->end = p->ready;
  iris_own_nodes = p;
#if IRIS_THREAD_MEM
  mem_own(); /* `node_pool_end` runs with its end */
#endif
  return p;
}

static void node_pool_end(void) {
  IrisNodePool *p = iris_own_nodes;
  if (!p)
    return;
  iris_own_nodes = NULL;
#ifdef _WIN32
  VirtualFree(p->base, 0, MEM_RELEASE);
#else
  munmap(p->base, (size_t)(p->limit - p->base));
#endif
  free(p->drops);
  free(((void **)p)[-1]);
}

void *iris_node_pool(void) {
  IrisNodePool *p = iris_own_nodes;
  return p ? p : node_pool_new();
}

static void node_drop(IrisNodePool *p, char *node, const IrisNodeType *type) {
  if (p->dropped == p->drops_room) {
    int64_t room = p->drops_room ? p->drops_room * 2 : 64;
    IrisNodeDrop *more =
        (IrisNodeDrop *)realloc(p->drops, (size_t)room * sizeof *more);
    if (!more)
      node_out_of_memory();
    p->drops = more;
    p->drops_room = room;
  }
  p->drops[p->dropped].node = node;
  p->drops[p->dropped++].type = type;
}

/* The tree with this node at its top has no owner any more. */
void iris_node_drop(void *node, const void *type) {
  if ((uintptr_t)node >= 4096)
    node_drop((IrisNodePool *)iris_node_pool(), (char *)node,
              (const IrisNodeType *)type);
}

/* Puts the nodes of every dropped tree into the lists of free ones. */
static void node_settle(IrisNodePool *p) {
  p->moves++;
  while (p->dropped > 0) {
    IrisNodeDrop top = p->drops[--p->dropped];
    int32_t variant = top.type->only >= 0 ? top.type->only : (uint8_t)*top.node;
    for (const IrisNodeLink *l = top.type->links; l->variant >= 0; l++) {
      if (l->variant != variant)
        continue;
      int32_t steps;
      memcpy(&steps, top.node + l->at, sizeof steps);
      if (steps < NODE_TAGS)
        node_drop(p, top.node + (ptrdiff_t)steps * 4, l->type);
    }
    uint32_t *list = &p->free_nodes[top.type->size / 4];
    memcpy(top.node, list, sizeof *list);
    *list = (uint32_t)((top.node - p->base) / 4) + 1;
    p->free_bytes += top.type->size;
  }
}

/* A node for a program that is at the end of the memory for them. */
void *iris_node_more(void *pool, int64_t size) {
  IrisNodePool *p = (IrisNodePool *)pool;
  uint32_t *list = &p->free_nodes[size / 4];
  int64_t used = p->at - p->base;
  if (p->dropped > 0 && (!*list || p->free_bytes < used / 4))
    node_settle(p);
  if (used > 0 && p->free_bytes == used) { /* all of it: from the start again */
    memset(p->free_nodes, 0, sizeof p->free_nodes);
    p->free_bytes = 0;
    p->moves++;
    p->at = p->base;
  } else if (*list && p->free_bytes >= used / 4) {
    char *node = p->base + (size_t)(*list - 1) * 4;
    memcpy(list, node, sizeof *list);
    p->free_bytes -= size;
    p->moves++;
    return node;
  }
  if (p->ready - p->at < size)
    node_grow(p);
  p->end = p->ready;
  char *node = p->at;
  p->at += size;
  return node;
}

/* Bytes of this thread's nodes that have an owner. */
static int64_t node_bytes_live(void) {
  IrisNodePool *p = iris_own_nodes;
  if (!p)
    return 0;
  node_settle(p);
  return p->at - p->base - p->free_bytes;
}
#else
static int64_t node_bytes_live(void) { return 0; }
#endif

static char *xstrdup(const char *s) {
  if (!s)
    return NULL;
  size_t n = strlen(s) + 1;
  char *d = xmalloc(n);
  memcpy(d, s, n);
  return d;
}

void *iris_alloc_bytes(uint64_t bytes) {
  return xmalloc(allocation_bytes(bytes ? bytes : 1, 1));
}

void iris_free_bytes(void *ptr) { xfree(ptr); }

/* Derived from LLVM compiler-rt's x86_64/chkstk.S (Apache-2.0 WITH
 * LLVM-exception):
 * https://github.com/llvm/llvm-project/blob/main/compiler-rt/lib/builtins/x86_64/chkstk.S
 *
 * Canonical compiler-rt stack probe for the Windows x86-64 ABI. LLVM's MinGW
 * object writer calls `___chkstk_ms` before reserving a frame larger than one
 * page. ORC has no archive-link step from which to obtain libgcc's copy, so the
 * JIT registers this routine under that external name. It probes without
 * changing RSP and preserves RAX/RCX, as required by the ABI. */
#if defined(_WIN64) && defined(__x86_64__) &&                                  \
    (defined(__GNUC__) || defined(__clang__))
__attribute__((naked)) void iris_chkstk_ms(void) {
  __asm__("pushq %rcx\n\t"
          "pushq %rax\n\t"
          "cmpq $0x1000, %rax\n\t"
          "leaq 24(%rsp), %rcx\n\t"
          "jb 2f\n\t"
          "1:\n\t"
          "subq $0x1000, %rcx\n\t"
          "testq %rcx, (%rcx)\n\t"
          "subq $0x1000, %rax\n\t"
          "cmpq $0x1000, %rax\n\t"
          "ja 1b\n\t"
          "2:\n\t"
          "subq %rax, %rcx\n\t"
          "testq %rcx, (%rcx)\n\t"
          "popq %rax\n\t"
          "popq %rcx\n\t"
          "retq\n\t");
}
#else
void iris_chkstk_ms(void) {}
#endif

/* GCC/MinGW may inject a call to `__main` at the beginning of a function named
 * `main`.  A normal executable obtains it from libgcc; an ORC object has no
 * archive-link step, so the JIT maps `__main` to this equivalent no-op. */
void iris_mingw_main(void) {}

/* LLVM joins sin(x) and cos(x) of one x into a call of `sincos`, which MinGW
 * has in a static library only: the JIT finds it here instead. */
void iris_sincos(double x, double *sine, double *cosine) {
  *sine = sin(x);
  *cosine = cos(x);
}
void iris_sincosf(float x, float *sine, float *cosine) {
  *sine = sinf(x);
  *cosine = cosf(x);
}

// ---------------------------------------------------------------------------
// Boxing / Unboxing
// ---------------------------------------------------------------------------

static inline IrisVal *iris_alloc_val(IrisTag tag) {
  IrisVal *r = (IrisVal *)xmalloc(sizeof(IrisVal));
  r->tag = tag;
  r->vflags = 0;
  return r;
}

static IrisVal *box_heap_ref(IrisTag tag, void *ptr, int32_t rc_kind) {
  IrisVal *r = iris_alloc_val(tag);
  r->ptr = ptr;
  if (ptr)
    iris_retain_kind(ptr, rc_kind);
  return r;
}

static void *unbox_heap_ref(IrisVal *v, IrisTag expected_tag,
                            const char *name) {
  if (!v)
    return NULL;
  if (v->tag == expected_tag)
    return v->ptr;
  fprintf(stderr, "iris: %s type mismatch (tag=%d)\n", name, v->tag);
  iris_fatal();
}

IrisVal *iris_box_i64(int64_t v) {
  IrisVal *r = iris_alloc_val(IRIS_TAG_I64);
  r->i64 = v;
  return r;
}
IrisVal *iris_box_i32(int32_t v) {
  IrisVal *r = iris_alloc_val(IRIS_TAG_I32);
  r->i32 = v;
  return r;
}
IrisVal *iris_box_u64(uint64_t v) {
  IrisVal *r = iris_alloc_val(v > INT64_MAX ? IRIS_TAG_U64 : IRIS_TAG_I64);
  r->i64 = (int64_t)v;
  return r;
}
IrisVal *iris_box_f64(double v) {
  IrisVal *r = iris_alloc_val(IRIS_TAG_F64);
  r->f64 = v;
  return r;
}
IrisVal *iris_box_f32(float v) {
  IrisVal *r = iris_alloc_val(IRIS_TAG_F32);
  r->f32 = v;
  return r;
}
IrisVal *iris_box_bool(int v) {
  IrisVal *r = iris_alloc_val(IRIS_TAG_BOOL);
  r->boolean = (uint8_t)(v != 0);
  return r;
}
IrisVal *iris_box_str(const char *s) {
  IrisVal *r = iris_alloc_val(IRIS_TAG_STR);
  r->str = xstrdup(s);
  if (r->str)
    iris_retain_kind(r->str, IRIS_RC_STR);
  return r;
}
/* Box a string this function just allocated, taking ownership of it. Like
 * iris_box_str, the box holds one counted reference, so freeing the box
 * releases exactly that reference. A box that held an uncounted string would
 * release a count someone else took: a record field retained from a split
 * list was freed with the list (and its memory reused) while still in use. */
static IrisVal *box_owned_str(char *s) {
  IrisVal *r = iris_alloc_val(IRIS_TAG_STR);
  r->str = s;
  if (s)
    iris_retain_kind(s, IRIS_RC_STR);
  return r;
}
IrisVal *iris_box_list(IrisList *list) {
  return box_heap_ref(IRIS_TAG_LIST, list, IRIS_RC_LIST);
}
/* A struct is stored as an IrisList of boxed field values -- the shape every
 * generic value walker in this file already expects. See known-issues #61. */
IrisVal *iris_box_struct(IrisList *fields) {
  return box_heap_ref(IRIS_TAG_STRUCT, fields, IRIS_RC_LIST);
}
IrisVal *iris_box_native_object(void *object) {
  return box_heap_ref(IRIS_TAG_NATIVE_OBJECT, object, IRIS_RC_NATIVE_OBJECT);
}
#ifdef IRIS_SANITIZED
/* Built with IRIS_SANITIZE: allow IRIS_SANITIZE_LEAKS=1 to enable LeakSanitizer
 * during leak-hunting runs while keeping fast memory-error checks by default.
 */
const char *__asan_default_options(void) {
  const char *leaks = getenv("IRIS_SANITIZE_LEAKS");
  if (leaks && leaks[0] && leaks[0] != '0')
    return "";
  return "detect_leaks=0";
}
#endif
/* A fixed array of scalars put in a generic slot: a closure capture, a list
 * element, a spawn environment. Generated code keeps such an array on the
 * stack, so the slot gets a heap copy, owned by the box and freed with it.
 * Arrays are values -- the interpreter copies them into the slot too. The
 * raw stack address used to go in, and freeing the closure free()d it. */
IrisVal *iris_box_scalar_array(const void *data, int64_t bytes) {
  void *copy = xmalloc(bytes > 0 ? (size_t)bytes : 1);
  if (bytes > 0 && data)
    memcpy(copy, data, (size_t)bytes);
  return box_heap_ref(IRIS_TAG_NATIVE_OBJECT, copy, IRIS_RC_NATIVE_OBJECT);
}
IrisVal *iris_box_task(void *task) {
  return box_heap_ref(IRIS_TAG_TASK, task, IRIS_RC_TASK);
}
IrisVal *iris_box_tensor(void *tensor) {
  return box_heap_ref(IRIS_TAG_TENSOR, tensor, IRIS_RC_TENSOR);
}
IrisVal *iris_box_map(IrisMap *map) {
  return box_heap_ref(IRIS_TAG_MAP, map, IRIS_RC_MAP);
}
IrisVal *iris_box_option(IrisOption *opt) {
  return box_heap_ref(IRIS_TAG_OPTION, opt, IRIS_RC_OPTION);
}
IrisVal *iris_box_result(IrisResult *res) {
  return box_heap_ref(IRIS_TAG_RESULT, res, IRIS_RC_RESULT);
}
IrisVal *iris_box_chan(IrisChannel *chan) {
  return box_heap_ref(IRIS_TAG_CHAN, chan, IRIS_RC_CHAN);
}
IrisVal *iris_box_task_group(IrisTaskGroup *tg) {
  return box_heap_ref(IRIS_TAG_TASK_GROUP, tg, IRIS_RC_TASK_GROUP);
}
IrisVal *iris_box_weak_ref(IrisWeakRef *w) {
  return box_heap_ref(IRIS_TAG_WEAK_REF, w, IRIS_RC_WEAK_REF);
}
IrisVal *iris_box_atomic(IrisAtomic *atomic) {
  return box_heap_ref(IRIS_TAG_ATOMIC, atomic, IRIS_RC_ATOMIC);
}
IrisVal *iris_box_mutex(IrisMutex *mutex) {
  return box_heap_ref(IRIS_TAG_MUTEX, mutex, IRIS_RC_MUTEX);
}
IrisVal *iris_box_grad(IrisGrad *grad) {
  return box_heap_ref(IRIS_TAG_GRAD, grad, IRIS_RC_GRAD);
}
IrisVal *iris_box_sparse(IrisSparse *sparse) {
  return box_heap_ref(IRIS_TAG_SPARSE, sparse, IRIS_RC_SPARSE);
}

int64_t iris_unbox_i64(IrisVal *v) {
  if (!v)
    return 0;
  switch (v->tag) {
  case IRIS_TAG_I64:
  case IRIS_TAG_U64:
    return v->i64;
  case IRIS_TAG_I32:
    return (int64_t)v->i32;
  case IRIS_TAG_F64:
    return (int64_t)v->f64;
  case IRIS_TAG_F32:
    return (int64_t)v->f32;
  default:
    fprintf(stderr, "iris: unbox_i64 type mismatch (tag=%d)\n", v->tag);
    iris_fatal();
  }
}
double iris_unbox_f64(IrisVal *v) {
  if (!v)
    return 0.0;
  switch (v->tag) {
  case IRIS_TAG_F64:
    return v->f64;
  case IRIS_TAG_F32:
    return (double)v->f32;
  case IRIS_TAG_I64:
    return (double)v->i64;
  case IRIS_TAG_U64:
    return (double)(uint64_t)v->i64;
  case IRIS_TAG_I32:
    return (double)v->i32;
  default:
    fprintf(stderr, "iris: unbox_f64 type mismatch (tag=%d)\n", v->tag);
    iris_fatal();
  }
}
int iris_unbox_bool(IrisVal *v) {
  if (!v)
    return 0;
  if (v->tag == IRIS_TAG_BOOL)
    return (int)v->boolean;
  fprintf(stderr, "iris: unbox_bool type mismatch (tag=%d)\n", v->tag);
  iris_fatal();
}
char *iris_unbox_str(IrisVal *v) {
  if (!v)
    return (char *)"";
  if (v->tag == IRIS_TAG_STR)
    return v->str;
  fprintf(stderr, "iris: unbox_str type mismatch (tag=%d)\n", v->tag);
  iris_fatal();
}
IrisList *iris_unbox_list(IrisVal *v) {
  return (IrisList *)unbox_heap_ref(v, IRIS_TAG_LIST, "unbox_list");
}
IrisMap *iris_unbox_map(IrisVal *v) {
  return (IrisMap *)unbox_heap_ref(v, IRIS_TAG_MAP, "unbox_map");
}
IrisOption *iris_unbox_option(IrisVal *v) {
  return (IrisOption *)unbox_heap_ref(v, IRIS_TAG_OPTION, "unbox_option");
}
IrisResult *iris_unbox_result(IrisVal *v) {
  return (IrisResult *)unbox_heap_ref(v, IRIS_TAG_RESULT, "unbox_result");
}
IrisChannel *iris_unbox_chan(IrisVal *v) {
  return (IrisChannel *)unbox_heap_ref(v, IRIS_TAG_CHAN, "unbox_chan");
}
IrisTaskGroup *iris_unbox_task_group(IrisVal *v) {
  return (IrisTaskGroup *)unbox_heap_ref(v, IRIS_TAG_TASK_GROUP,
                                         "unbox_task_group");
}
IrisWeakRef *iris_unbox_weak_ref(IrisVal *v) {
  return (IrisWeakRef *)unbox_heap_ref(v, IRIS_TAG_WEAK_REF, "unbox_weak_ref");
}
IrisAtomic *iris_unbox_atomic(IrisVal *v) {
  return (IrisAtomic *)unbox_heap_ref(v, IRIS_TAG_ATOMIC, "unbox_atomic");
}
IrisMutex *iris_unbox_mutex(IrisVal *v) {
  return (IrisMutex *)unbox_heap_ref(v, IRIS_TAG_MUTEX, "unbox_mutex");
}
IrisGrad *iris_unbox_grad(IrisVal *v) {
  return (IrisGrad *)unbox_heap_ref(v, IRIS_TAG_GRAD, "unbox_grad");
}
IrisSparse *iris_unbox_sparse(IrisVal *v) {
  return (IrisSparse *)unbox_heap_ref(v, IRIS_TAG_SPARSE, "unbox_sparse");
}
void *iris_unbox_task(IrisVal *v) {
  return unbox_heap_ref(v, IRIS_TAG_TASK, "unbox_task");
}
void *iris_unbox_native_object(IrisVal *v) {
  return unbox_heap_ref(v, IRIS_TAG_NATIVE_OBJECT, "unbox_native_object");
}
void *iris_unbox_tensor(IrisVal *v) {
  return unbox_heap_ref(v, IRIS_TAG_TENSOR, "unbox_tensor");
}

/* The text IRIS prints for a float, the same on both backends (the
 * interpreter runs the same steps in format_float): the fewest significant
 * digits that read back as the same value, each precision tried with a
 * correctly rounded conversion, written without an exponent. NaN, inf and
 * -inf by name. `single` checks the round trip as an f32. `out` needs room
 * for 330 characters (the largest double written out in full). */
static void iris_format_float(double v, int single, char *out, size_t room) {
  if (isnan(v)) {
    snprintf(out, room, "NaN");
    return;
  }
  if (isinf(v)) {
    snprintf(out, room, v > 0 ? "inf" : "-inf");
    return;
  }
  if (v == 0.0) {
    snprintf(out, room, signbit(v) ? "-0" : "0");
    return;
  }
  int max = single ? 9 : 17;
  char sci[64];
  for (int p = 1; p <= max; p++) {
    snprintf(sci, sizeof(sci), "%.*e", p - 1, v);
    if (single ? (strtof(sci, NULL) == (float)v) : (strtod(sci, NULL) == v))
      break;
  }
  int negative = sci[0] == '-';
  const char *mantissa = sci + negative;
  const char *e = strchr(mantissa, 'e');
  char digits[32];
  int nd = 0;
  for (const char *c = mantissa; c < e && nd < 31; c++) {
    if (*c != '.')
      digits[nd++] = *c;
  }
  while (nd > 1 && digits[nd - 1] == '0')
    nd--;
  int exp = atoi(e + 1);
  char text[400];
  int w = 0;
  if (negative)
    text[w++] = '-';
  if (exp >= 0) {
    for (int i = 0; i <= exp; i++)
      text[w++] = i < nd ? digits[i] : '0';
    if (nd > exp + 1) {
      text[w++] = '.';
      for (int i = exp + 1; i < nd; i++)
        text[w++] = digits[i];
    }
  } else {
    text[w++] = '0';
    text[w++] = '.';
    for (int i = 0; i < -exp - 1; i++)
      text[w++] = '0';
    for (int i = 0; i < nd; i++)
      text[w++] = digits[i];
  }
  text[w] = '\0';
  snprintf(out, room, "%s", text);
}

// ---------------------------------------------------------------------------
// Internal print helper
// ---------------------------------------------------------------------------

// Tag-only enum values stored in struct fields or passed across generic pointer
// slots use small integer tags encoded directly in the pointer address
// (0..0xFFFF). Never dereference or RC-track them as heap allocations.
static inline int iris_is_immediate_tag(const void *ptr) {
  return (uintptr_t)ptr <= (uintptr_t)0xFFFF;
}

/* A boxed value as `to_str` shows it (`iris_value_to_str`). Printing had its
 * own copy of the formatting, which already differed from `to_str` (a list
 * printed as `[1, 2]` but converted to `<val:6>`; #166). */
static void print_val_inline(IrisVal *v) {
  char *s = iris_value_to_str(v);
  fputs(s, stdout);
  xfree(s);
}

// ---------------------------------------------------------------------------
// Print (public)
// ---------------------------------------------------------------------------

void iris_print(void *v) {
  if (!v) {
    printf("unit\n");
    return;
  }
  print_val_inline((IrisVal *)v);
  printf("\n");
}
void iris_print_i64(int64_t v) { printf("%" PRId64 "\n", v); }
void iris_print_u64(uint64_t v) { printf("%" PRIu64 "\n", v); }
void iris_print_i32(int32_t v) { printf("%d\n", v); }
void iris_print_f64(double v) {
  char t[400];
  iris_format_float(v, 0, t, sizeof(t));
  printf("%s\n", t);
}
void iris_print_f32(float v) {
  char t[400];
  iris_format_float((double)v, 1, t, sizeof(t));
  printf("%s\n", t);
}
void iris_print_bool(int v) { printf("%s\n", v ? "true" : "false"); }
void iris_print_str(const char *s) { printf("%s\n", s ? s : ""); }
int64_t iris_eprint_line(const char *s) {
  fflush(stdout); /* so that both come in the order of the program */
  fprintf(stderr, "%s\n", s ? s : "");
  return 0;
}

void iris_panic(const char *msg) {
  const char *m = msg ? msg : "(null)";
  char text[2048];
  snprintf(text, sizeof text, "program panicked: %s", m);
  /* An assert's message already says where it is. */
  iris_report_and_exit("E0406", text, strstr(m, ".iris:") == NULL);
}

void iris_bounds_check_abort(int64_t index, int64_t size) {
  iris_runtime_error("E0403",
                     "index %" PRId64 " is out of bounds for length %" PRId64,
                     index, size);
}

void iris_bounds_check(int64_t index, int64_t size) {
  if (index < 0 || index >= size)
    iris_bounds_check_abort(index, size);
}

/* iris_panic_at — like iris_panic but includes a compile-time source location
 * string (e.g. "in function 'foo'") embedded by the IRIS LLVM codegen. */
void iris_panic_at(const char *msg, const char *location) {
  (void)location;
  iris_panic(msg);
}

// ---------------------------------------------------------------------------
// I/O
// ---------------------------------------------------------------------------

/* Standard input byte by byte, unless someone types it: as text, Windows takes
 * a byte 0x1A in a file for its end. The line reader below knows "\r\n". */
static void stdin_as_it_is(void) {
#ifdef _WIN32
  static int64_t done = 0;
  if (iris_atom_load_i64(&done))
    return;
  iris_atom_store_i64(&done, 1);
  if (!_isatty(_fileno(stdin)))
    _setmode(_fileno(stdin), _O_BINARY);
#endif
}

/* One whole line of stdin, without its line ending ("\n" or "\r\n"); "" at
 * end of input. Lines of any length are read whole: a fixed buffer split a
 * long line into several reads. Caller frees with free(). */
static char *read_stdin_line(void) {
  stdin_as_it_is();
#ifdef _WIN32
  char *typed = win_console_line(0);
  if (typed) {
    typed[strcspn(typed, "\r\n")] = '\0';
    return typed;
  }
#endif
  size_t cap = 256, n = 0;
  char *buf = (char *)malloc(cap);
  if (!buf)
    return NULL;
  int c;
  while ((c = fgetc(stdin)) != EOF && c != '\n') {
    if (n + 1 >= cap) {
      char *grown = (char *)realloc(buf, cap * 2);
      if (!grown) {
        free(buf);
        return NULL;
      }
      buf = grown;
      cap *= 2;
    }
    buf[n++] = (char)c;
  }
  if (n > 0 && buf[n - 1] == '\r')
    n--;
  buf[n] = '\0';
  return buf;
}

char *iris_read_line(void) {
  char *line = read_stdin_line();
  char *s = xstrdup(line ? line : "");
  free(line);
  return s;
}

/* Number parsing shared by parse_i64/parse_f64 and read_i64/read_f64. It
 * follows the interpreter, which uses Rust's grammar: surrounding whitespace
 * is ignored, the whole rest must be the number, hex is not a float, and a
 * float too large or small for f64 becomes inf or 0 rather than failing. */
static const char *trimmed(const char *s, const char **end);

/* A trimmed copy of s, or NULL when nothing is left. Caller frees. */
static char *trimmed_copy(const char *s) {
  if (!s)
    return NULL;
  const char *end;
  s = trimmed(s, &end);
  size_t n = (size_t)(end - s);
  if (n == 0)
    return NULL;
  char *t = (char *)malloc(n + 1);
  if (!t)
    return NULL;
  memcpy(t, s, n);
  t[n] = '\0';
  return t;
}

static int parse_i64_text(const char *s, int64_t *out) {
  char *t = trimmed_copy(s);
  if (!t)
    return 0;
  char *end;
  errno = 0;
  long long v = strtoll(t, &end, 10);
  int ok = end != t && *end == '\0' && errno == 0;
  free(t);
  if (ok)
    *out = (int64_t)v;
  return ok;
}

static int parse_f64_text(const char *s, double *out) {
  char *t = trimmed_copy(s);
  if (!t)
    return 0;
  const char *body = (t[0] == '+' || t[0] == '-') ? t + 1 : t;
  /* strtod also reads hex floats and "nan(...)"; Rust reads neither. */
  if ((body[0] == '0' && (body[1] == 'x' || body[1] == 'X')) ||
      strchr(t, '(') != NULL) {
    free(t);
    return 0;
  }
  char *end;
  double v = strtod(t, &end);
  int ok = end != t && *end == '\0';
  free(t);
  if (ok)
    *out = v;
  return ok;
}

/* read_i64/read_f64 read one line and parse it; a line that is not a number
 * (or end of input) reads as 0. Reading a token with scanf left the rest of
 * the line for the next read_line, which the interpreter does not do. Use
 * read_line with parse_i64/parse_f64 to tell bad input from 0. */
int64_t iris_read_i64(void) {
  char *line = read_stdin_line();
  int64_t v = 0;
  if (!line || !parse_i64_text(line, &v))
    v = 0;
  free(line);
  return v;
}
double iris_read_f64(void) {
  char *line = read_stdin_line();
  double v = 0.0;
  if (!line || !parse_f64_text(line, &v))
    v = 0.0;
  free(line);
  return v;
}

// ---------------------------------------------------------------------------
// String operations
// ---------------------------------------------------------------------------

int64_t iris_str_len(const char *s) { return (int64_t)strlen(s); }

char *iris_str_concat(const char *a, const char *b) {
  size_t la = strlen(a), lb = strlen(b);
  char *r = xmalloc(la + lb + 1);
  memcpy(r, a, la);
  memcpy(r + la, b, lb + 1);
  return r;
}

char *iris_str_concat_i64_buf(const char *prefix, int64_t v, char *stack_buf,
                              size_t buf_cap) {
  char digits[24];
  int pos = (int)sizeof(digits) - 1;
  digits[pos] = '\0';
  uint64_t u = (v < 0) ? (uint64_t)(-(v + 1)) + 1ULL : (uint64_t)v;
  do {
    digits[--pos] = (char)('0' + (u % 10ULL));
    u /= 10ULL;
  } while (u != 0ULL);
  if (v < 0)
    digits[--pos] = '-';
  size_t dlen = (sizeof(digits) - 1) - (size_t)pos;
  size_t plen = prefix ? strlen(prefix) : 0;
  size_t total = plen + dlen + 1;
  char *dst =
      (stack_buf && total <= buf_cap) ? stack_buf : (char *)xmalloc(total);
  if (plen > 0)
    memcpy(dst, prefix, plen);
  memcpy(dst + plen, digits + pos, dlen + 1);
  return dst;
}

void iris_str_buf_release(char *ptr, const char *stack_buf) {
  if (ptr && ptr != stack_buf)
    xfree(ptr);
}

int iris_str_eq(const char *a, const char *b) { return strcmp(a, b) == 0; }
int64_t iris_str_cmp(const char *a, const char *b) {
  return (int64_t)strcmp(a, b);
}
int iris_str_contains(const char *s, const char *sub) {
  return strstr(s, sub) != NULL;
}
int iris_str_starts_with(const char *s, const char *pfx) {
  return strncmp(s, pfx, strlen(pfx)) == 0;
}
int iris_str_ends_with(const char *s, const char *sfx) {
  size_t ls = strlen(s), lp = strlen(sfx);
  return lp <= ls && strcmp(s + ls - lp, sfx) == 0;
}

/* Letter case beyond ASCII, from a table both backends read: `toupper` knows
 * single bytes only and follows the C locale. Each list is in order. */
typedef struct {
  uint32_t first, last, step;
  int32_t difference;
} CaseRange;
typedef struct {
  uint32_t from, to[3];
} CaseLong;
#define IRIS_UPPER(a, b, s, d)
#define IRIS_LOWER(a, b, s, d)
#define IRIS_UPPER_LONG(c, x, y, z)
#define IRIS_LOWER_LONG(c, x, y, z)
#undef IRIS_UPPER
#define IRIS_UPPER(a, b, s, d) {a, b, s, d},
static const CaseRange upper_ranges[] = {
#include "iris_case.inc"
};
#undef IRIS_UPPER
#define IRIS_UPPER(a, b, s, d)
#undef IRIS_LOWER
#define IRIS_LOWER(a, b, s, d) {a, b, s, d},
static const CaseRange lower_ranges[] = {
#include "iris_case.inc"
};
#undef IRIS_LOWER
#define IRIS_LOWER(a, b, s, d)
#undef IRIS_UPPER_LONG
#define IRIS_UPPER_LONG(c, x, y, z) {c, {x, y, z}},
static const CaseLong upper_longs[] = {
#include "iris_case.inc"
};
#undef IRIS_UPPER_LONG
#define IRIS_UPPER_LONG(c, x, y, z)
#undef IRIS_LOWER_LONG
#define IRIS_LOWER_LONG(c, x, y, z) {c, {x, y, z}},
static const CaseLong lower_longs[] = {
#include "iris_case.inc"
};
#undef IRIS_UPPER
#undef IRIS_LOWER
#undef IRIS_UPPER_LONG
#undef IRIS_LOWER_LONG
#define LEN(a) (sizeof(a) / sizeof((a)[0]))

/* Puts what the letter `c` becomes in `to`; returns how many characters that
 * is, or 0 when `c` stays as it is. */
static int case_of(uint32_t c, int upper, uint32_t to[3]) {
  if (c < 0x80) {
    int changes = upper ? (c >= 'a' && c <= 'z') : (c >= 'A' && c <= 'Z');
    to[0] = c ^ 0x20;
    return changes;
  }
  const CaseRange *ranges = upper ? upper_ranges : lower_ranges;
  size_t low = 0, high = upper ? LEN(upper_ranges) : LEN(lower_ranges);
  while (low < high) {
    size_t mid = (low + high) / 2;
    if (ranges[mid].last < c)
      low = mid + 1;
    else
      high = mid;
  }
  size_t count = upper ? LEN(upper_ranges) : LEN(lower_ranges);
  if (low < count && c >= ranges[low].first &&
      (c - ranges[low].first) % ranges[low].step == 0) {
    to[0] = (uint32_t)((int32_t)c + ranges[low].difference);
    return 1;
  }
  const CaseLong *longs = upper ? upper_longs : lower_longs;
  count = upper ? LEN(upper_longs) : LEN(lower_longs);
  for (size_t i = 0; i < count && longs[i].from <= c; i++)
    if (longs[i].from == c) {
      int n = 0;
      while (n < 3 && longs[i].to[n]) {
        to[n] = longs[i].to[n];
        n++;
      }
      return n;
    }
  return 0;
}
static int is_cased(uint32_t c) {
  uint32_t to[3];
  return case_of(c, 0, to) || case_of(c, 1, to);
}
/* The character at `s`, and its length in `*n`; a byte that begins none is one
 * by itself (UINT32_MAX, which has no case). */
static uint32_t utf8_decode(const char *s, size_t *n) {
  const unsigned char *u = (const unsigned char *)s;
  size_t want = u[0] < 0x80 ? 1 : u[0] >= 0xF0 ? 4 : u[0] >= 0xE0 ? 3 : 2;
  uint32_t c = want == 1 ? u[0] : u[0] & (0xFFu >> (want + 1));
  *n = 1;
  if (want > 1 && u[0] < 0xC0)
    return UINT32_MAX;
  for (size_t i = 1; i < want; i++) {
    if ((u[i] & 0xC0) != 0x80)
      return UINT32_MAX;
    c = c << 6 | (u[i] & 0x3F);
  }
  *n = want;
  return c;
}
static size_t utf8_encode(uint32_t c, char *out) {
  if (c < 0x80) {
    out[0] = (char)c;
    return 1;
  }
  size_t n = c < 0x800 ? 2 : c < 0x10000 ? 3 : 4;
  for (size_t i = n - 1; i > 0; i--, c >>= 6)
    out[i] = (char)(0x80 | (c & 0x3F));
  out[0] = (char)((0xF00u >> n) | c);
  return n;
}
static char *change_case(const char *s, int upper) {
  size_t n = strlen(s), wide = 0;
  for (size_t i = 0; i < n; i++)
    wide |= (unsigned char)s[i] & 0x80;
  /* A letter takes at most three times the room of the one it was. */
  char *r = xmalloc((wide ? 3 * n : n) + 1);
  size_t used = 0;
  uint32_t before = UINT32_MAX;
  for (size_t i = 0; i < n;) {
    uint32_t to[3];
    size_t len, after_len;
    uint32_t c = utf8_decode(s + i, &len);
    int count = c == UINT32_MAX ? 0 : case_of(c, upper, to);
    /* The last letter of a Greek word has a form of its own. */
    if (!upper && c == 0x3A3 && before != UINT32_MAX && is_cased(before) &&
        !(s[i + len] && is_cased(utf8_decode(s + i + len, &after_len))))
      to[0] = 0x3C2;
    if (count == 0) {
      memcpy(r + used, s + i, len);
      used += len;
    }
    for (int k = 0; k < count; k++)
      used += utf8_encode(to[k], r + used);
    before = c;
    i += len;
  }
  r[used] = '\0';
  if (!wide)
    return r;
  char *exact = xmalloc(used + 1);
  memcpy(exact, r, used + 1);
  xfree(r);
  return exact;
}
char *iris_str_to_upper(const char *s) { return change_case(s, 1); }
char *iris_str_to_lower(const char *s) { return change_case(s, 0); }

/* White space as Unicode defines it. */
static int is_space(uint32_t c) {
  return (c >= 9 && c <= 13) || c == 32 || c == 0x85 || c == 0xA0 ||
         c == 0x1680 || (c >= 0x2000 && c <= 0x200A) || c == 0x2028 ||
         c == 0x2029 || c == 0x202F || c == 0x205F || c == 0x3000;
}
/* The part of `s` between the white space around it. */
static const char *trimmed(const char *s, const char **end) {
  size_t n;
  while (*s && is_space(utf8_decode(s, &n)))
    s += n;
  const char *e = s + strlen(s);
  while (e > s) {
    const char *last = e - 1;
    while (last > s && ((unsigned char)*last & 0xC0) == 0x80)
      last--;
    if (!is_space(utf8_decode(last, &n)) || last + n != e)
      break;
    e = last;
  }
  *end = e;
  return s;
}
char *iris_str_trim(const char *s) {
  const char *end;
  s = trimmed(s, &end);
  size_t n = (size_t)(end - s);
  char *r = xmalloc(n + 1);
  memcpy(r, s, n);
  r[n] = '\0';
  return r;
}
char *iris_str_repeat(const char *s, int64_t n) {
  if (n <= 0 || !*s) {
    char *r = xmalloc(1);
    r[0] = '\0';
    return r;
  }
  size_t ls = strlen(s);
  /* Check the signed addressable byte limit before multiplying. Include
   * the terminator, and compare before narrowing n on 32-bit targets. */
  if ((uint64_t)n > (PTRDIFF_MAX - 1u) / ls) {
    iris_runtime_error("E0409", "integer overflow in string repetition");
    iris_fatal();
  }
  size_t total = ls * (size_t)n;
  char *r = xmalloc(total + 1);
  if (ls == 1) {
    memset(r, (unsigned char)*s, total);
  } else {
    memcpy(r, s, ls);
    /* Double the initialized prefix. The final partial copy never overlaps. */
    for (size_t used = ls; used < total;) {
      size_t bytes = used < total - used ? used : total - used;
      memcpy(r + used, r, bytes);
      used += bytes;
    }
  }
  r[total] = '\0';
  return r;
}
int64_t iris_str_index(const char *s, int64_t i) {
  size_t n = strlen(s);
  if (i < 0 || (size_t)i >= n) {
    iris_runtime_error("E0403",
                       "index %" PRId64 " is out of bounds for length %zu",
                       (int64_t)i, n);
    iris_fatal();
  }
  return (int64_t)(unsigned char)s[i];
}
char *iris_str_slice(const char *s, int64_t start, int64_t end_idx) {
  size_t n = strlen(s);
  if (start < 0)
    start = 0;
  if (end_idx > 0 && (uint64_t)end_idx > n)
    end_idx = (int64_t)n;
  /* Byte offsets select only whole UTF-8 code points inside the range. */
  while (start < end_idx && ((unsigned char)s[start] & 0xc0) == 0x80)
    start++;
  while (start < end_idx && ((unsigned char)s[end_idx] & 0xc0) == 0x80)
    end_idx--;
  if (start >= end_idx) {
    char *r = xmalloc(1);
    r[0] = '\0';
    return r;
  }
  size_t len = (size_t)(end_idx - start);
  char *r = xmalloc(len + 1);
  memcpy(r, s + start, len);
  r[len] = '\0';
  return r;
}
IrisOption *iris_str_find(const char *s, const char *sub) {
  const char *p = strstr(s, sub);
  if (!p)
    return iris_make_none();
  return iris_make_some(iris_box_i64((int64_t)(p - s)));
}
char *iris_str_replace(const char *s, const char *old_s, const char *new_s) {
  size_t ls = strlen(s), lo = strlen(old_s), ln = strlen(new_s);
  if (lo == 0)
    return xstrdup(s);
  size_t count = 0;
  const char *p = s;
  while ((p = strstr(p, old_s)) != NULL) {
    count++;
    p += lo;
  }
  size_t rlen = ls + count * (ln - lo);
  char *r = xmalloc(rlen + 1);
  char *w = r;
  p = s;
  const char *next;
  while ((next = strstr(p, old_s)) != NULL) {
    size_t seg = (size_t)(next - p);
    memcpy(w, p, seg);
    w += seg;
    memcpy(w, new_s, ln);
    w += ln;
    p = next + lo;
  }
  strcpy(w, p);
  return r;
}
char *iris_const_str(void) {
  return (char *)"";
} /* fallback; should never be reached */

/* Phase 95: split/join */
/* The bytes of the UTF-8 character that `s`, which is not at its end, starts
 * with: the first byte and those that continue it. */
static size_t utf8_char_len(const char *s) {
  size_t n = 1;
  while (((unsigned char)s[n] & 0xC0) == 0x80)
    n++;
  return n;
}

IrisList *iris_str_split(const char *s, const char *delim) {
  IrisList *result = iris_list_new();
  size_t dlen = strlen(delim);
  if (dlen == 0) {
    /* split into individual characters */
    while (*s) {
      size_t n = utf8_char_len(s);
      char *part = (char *)xmalloc(n + 1);
      memcpy(part, s, n);
      part[n] = '\0';
      iris_list_push(result, box_owned_str(part));
      s += n;
    }
    return result;
  }
  const char *p = s;
  const char *found;
  while ((found = strstr(p, delim)) != NULL) {
    size_t seg = (size_t)(found - p);
    char *part = (char *)xmalloc(seg + 1);
    memcpy(part, p, seg);
    part[seg] = '\0';
    iris_list_push(result, box_owned_str(part));
    p = found + dlen;
  }
  /* last segment */
  iris_list_push(result, box_owned_str(xstrdup(p)));
  return result;
}

char *iris_str_join(IrisList *list, const char *delim) {
  if (!list || list->len == 0)
    return xstrdup("");
  iris_list_ensure_boxed(list);
  size_t dlen = strlen(delim);
  size_t total = 0;
  for (int64_t i = 0; i < list->len; i++) {
    IrisVal *v = list->data[i];
    if (v && v->tag == IRIS_TAG_STR && v->str)
      total += strlen(v->str);
    if (i + 1 < list->len)
      total += dlen;
  }
  char *r = (char *)xmalloc(total + 1);
  char *w = r;
  for (int64_t i = 0; i < list->len; i++) {
    IrisVal *v = list->data[i];
    if (v && v->tag == IRIS_TAG_STR && v->str) {
      size_t sl = strlen(v->str);
      memcpy(w, v->str, sl);
      w += sl;
    }
    if (i + 1 < list->len) {
      memcpy(w, delim, dlen);
      w += dlen;
    }
  }
  *w = '\0';
  return r;
}

// ---------------------------------------------------------------------------
// Typed value-to-string conversions
// ---------------------------------------------------------------------------

static char *whole_to_str(uint64_t u, int negative) {
  char buf[24];
  int pos = sizeof(buf) - 1;
  buf[pos] = '\0';
  do {
    buf[--pos] = (char)('0' + (u % 10ULL));
    u /= 10ULL;
  } while (u != 0ULL);
  if (negative)
    buf[--pos] = '-';
  size_t len = (sizeof(buf) - 1) - (size_t)pos;
  char *out = (char *)xmalloc(len + 1);
  memcpy(out, buf + pos, len + 1);
  return out;
}
char *iris_i64_to_str(int64_t v) {
  return whole_to_str(v < 0 ? 0 - (uint64_t)v : (uint64_t)v, v < 0);
}
char *iris_u64_to_str(uint64_t v) { return whole_to_str(v, 0); }
char *iris_i32_to_str(int32_t v) {
  char buf[24];
  snprintf(buf, sizeof(buf), "%d", v);
  return xstrdup(buf);
}
char *iris_f64_to_str(double v) {
  char buf[400];
  iris_format_float(v, 0, buf, sizeof(buf));
  return xstrdup(buf);
}
char *iris_f32_to_str(float v) {
  char buf[400];
  iris_format_float((double)v, 1, buf, sizeof(buf));
  return xstrdup(buf);
}
char *iris_bool_to_str(int v) { return xstrdup(v ? "true" : "false"); }
char *iris_str_to_str(const char *s) { return xstrdup(s); }

static IrisMapEntry **map_sorted_entries(IrisMap *m, size_t *count);

/* The text of a value: what `to_str` gives, `print` prints, and `format` and
 * f-strings insert. The interpreter's `Display` for `IrValue` gives the same
 * text, and must: the two backends disagreed for lists, maps and tuples
 * (`<val:6>` here, `list(2 items)` there; known-issues #166).
 *
 * Inside a container a string is quoted, so `["a", "b"]` and `err("bad")`
 * show where each string starts and ends. A map keeps its keys as text, so
 * they are quoted too, and come in key order: `{"a": 1, "b": 2}`. Records and
 * enums carry no names at run time; the compiler refuses to show them. */
typedef struct {
  char *data;
  size_t len, cap;
} ShowBuf;

static void show_put(ShowBuf *b, const char *s) {
  size_t n = strlen(s);
  if (b->len + n + 1 > b->cap) {
    size_t cap = b->cap ? b->cap : 64;
    while (b->len + n + 1 > cap)
      cap *= 2;
    b->data = xrealloc(b->data, cap);
    b->cap = cap;
  }
  memcpy(b->data + b->len, s, n + 1);
  b->len += n;
}

/* Appends `s`, which the caller made, and frees it. */
static void show_own(ShowBuf *b, char *s) {
  show_put(b, s);
  xfree(s);
}

static inline IrisVal *list_at(IrisList *l, size_t i, IrisVal *spare);
static void show_val(ShowBuf *b, IrisVal *v, int nested) {
  if (!v) {
    show_put(b, "unit");
    return;
  }
  if (iris_is_immediate_tag(v)) {
    show_own(b, iris_i64_to_str((int64_t)(uintptr_t)v));
    return;
  }
  switch (v->tag) {
  case IRIS_TAG_I64:
    show_own(b, iris_i64_to_str(v->i64));
    return;
  case IRIS_TAG_U64:
    show_own(b, iris_u64_to_str((uint64_t)v->i64));
    return;
  case IRIS_TAG_I32:
    show_own(b, iris_i32_to_str(v->i32));
    return;
  case IRIS_TAG_F64:
    show_own(b, iris_f64_to_str(v->f64));
    return;
  case IRIS_TAG_F32:
    show_own(b, iris_f32_to_str(v->f32));
    return;
  case IRIS_TAG_BOOL:
    show_put(b, v->boolean ? "true" : "false");
    return;
  case IRIS_TAG_STR:
    if (nested)
      show_put(b, "\"");
    show_put(b, v->str ? v->str : "");
    if (nested)
      show_put(b, "\"");
    return;
  case IRIS_TAG_UNIT:
    show_put(b, "unit");
    return;
  case IRIS_TAG_TENSOR: {
    IrisTensor *t = (IrisTensor *)v->ptr;
    show_put(b, "tensor<");
    for (int32_t i = 0; t && i < t->ndim; i++) {
      if (i > 0)
        show_put(b, "x");
      show_own(b, iris_i64_to_str(t->shape[i]));
    }
    show_put(b, ">(");
    show_own(b, iris_i64_to_str(t ? t->numel : 0));
    show_put(b, " elements)");
    return;
  }
  case IRIS_TAG_SPARSE:
    show_put(b, "sparse(");
    show_own(b, iris_i64_to_str(iris_sparse_nnz((IrisSparse *)v->ptr)));
    show_put(b, " nonzeros)");
    return;
  case IRIS_TAG_GRAD:
    show_put(b, "grad(");
    show_own(b, iris_f64_to_str(iris_grad_value((IrisGrad *)v->ptr)));
    show_put(b, ", ");
    show_own(b, iris_f64_to_str(iris_grad_tangent((IrisGrad *)v->ptr)));
    show_put(b, ")");
    return;
  /* Options and results were missing once too: `to_str(s.find(..))` gave
   * `find: <val:8>` where the interpreter said `find: some(6)` (#51). */
  case IRIS_TAG_OPTION: {
    IrisOption *o = (IrisOption *)v->ptr;
    if (!o || !o->has_value) {
      show_put(b, "none");
      return;
    }
    show_put(b, "some(");
    show_val(b, o->value, 1);
    show_put(b, ")");
    return;
  }
  case IRIS_TAG_RESULT: {
    IrisResult *r = (IrisResult *)v->ptr;
    if (!r) {
      show_put(b, "unit");
      return;
    }
    show_put(b, r->is_ok ? "ok(" : "err(");
    show_val(b, r->value, 1);
    show_put(b, ")");
    return;
  }
  case IRIS_TAG_LIST:
  case IRIS_TAG_TUPLE: {
    IrisList *l = (IrisList *)v->ptr;
    int tuple = v->tag == IRIS_TAG_TUPLE;
    show_put(b, tuple ? "(" : "[");
    if (l) {
      IrisVal spare;
      for (size_t i = 0; i < l->len; i++) {
        if (i > 0)
          show_put(b, ", ");
        show_val(b, list_at(l, i, &spare), 1);
      }
    }
    show_put(b, tuple ? ")" : "]");
    return;
  }
  case IRIS_TAG_MAP: {
    IrisMap *m = (IrisMap *)v->ptr;
    show_put(b, "{");
    if (m) {
      size_t n;
      IrisMapEntry **entries = map_sorted_entries(m, &n);
      for (size_t i = 0; i < n; i++) {
        if (i > 0)
          show_put(b, ", ");
        show_put(b, "\"");
        show_put(b, entries[i]->key);
        show_put(b, "\": ");
        if (entries[i]->is_inline_i64)
          show_own(b, iris_i64_to_str(entries[i]->inline_i64));
        else
          show_val(b, entries[i]->val, 1);
      }
      free(entries);
    }
    show_put(b, "}");
    return;
  }
  case IRIS_TAG_ENUM: {
    IrisEnum *e = (IrisEnum *)v->ptr;
    char t[48];
    snprintf(t, sizeof(t), "variant(%" PRId64 ")", e ? e->tag : 0);
    show_put(b, t);
    return;
  }
  default: {
    char t[32];
    snprintf(t, sizeof(t), "<val:%d>", v->tag);
    show_put(b, t);
    return;
  }
  }
}

char *iris_value_to_str(IrisVal *v) {
  ShowBuf b = {NULL, 0, 0};
  show_val(&b, v, 0);
  if (!b.data)
    return xstrdup("");
  return b.data;
}

// Parse helpers
IrisOption *iris_parse_i64(const char *s) {
  int64_t v;
  if (!parse_i64_text(s, &v))
    return iris_make_none();
  return iris_make_some(iris_box_i64(v));
}
IrisOption *iris_parse_f64(const char *s) {
  double v;
  if (!parse_f64_text(s, &v))
    return iris_make_none();
  return iris_make_some(iris_box_f64(v));
}

// ---------------------------------------------------------------------------
// Math helpers
// ---------------------------------------------------------------------------

/* The least and the greatest value of an integer type (`IntKind::code`); the
 * latter by its bits for a u64. */
static const struct {
  int64_t least;
  uint64_t greatest;
} int_kinds[] = {{INT8_MIN, INT8_MAX},   {0, UINT8_MAX},
                 {INT32_MIN, INT32_MAX}, {0, UINT32_MAX},
                 {INT64_MIN, INT64_MAX}, {0, UINT64_MAX}};

/* `ir::ints::power`: exact, stopping the program where the result does not fit
 * the type. A negative exponent gives the whole part of the fraction. */
int64_t iris_pow_int(int64_t base, int64_t exp, int32_t kind) {
  int is_unsigned = kind == 5;
  int odd = (int)(exp & 1);
  if (exp == 0 || base == 1)
    return 1;
  if (base == -1 && !is_unsigned)
    return odd ? -1 : 1;
  if (exp < 0 && !is_unsigned) {
    if (base == 0)
      iris_div_zero_abort();
    return 0;
  }
  if (base == 0)
    return 0;
  int below = base < 0 && !is_unsigned;
  uint64_t size = below ? 0 - (uint64_t)base : (uint64_t)base;
  int negative = below && odd;
  uint64_t limit = negative ? 0 - (uint64_t)int_kinds[kind].least
                            : int_kinds[kind].greatest;
  uint64_t value = 1;
  /* Each step at least doubles it, so this ends within 64 of them. */
  for (uint64_t n = (uint64_t)exp; n > 0; n--) {
    if (value > limit / size)
      iris_overflow_abort(is_unsigned ? 14 : 6, base, exp);
    value *= size;
  }
  return (int64_t)(negative ? 0 - value : value);
}
int64_t iris_min_i64(int64_t a, int64_t b) { return a < b ? a : b; }
int64_t iris_max_i64(int64_t a, int64_t b) { return a > b ? a : b; }
double iris_sign_f64(double v) {
  return v > 0.0 ? 1.0 : (v < 0.0 ? -1.0 : 0.0);
}
double iris_clamp_f64(double x, double lo, double hi) {
  return x < lo ? lo : (x > hi ? hi : x);
}
double iris_pow_f64(double base, double exp) { return pow(base, exp); }
double iris_min_f64(double a, double b) { return a < b ? a : b; }
double iris_max_f64(double a, double b) { return a > b ? a : b; }

// ---------------------------------------------------------------------------
// Option
// ---------------------------------------------------------------------------

IrisOption *iris_make_some(IrisVal *val) {
  IrisOption *o = xmalloc(sizeof(IrisOption));
  o->has_value = 1;
  o->value = val;
  if (val)
    iris_retain(val);
  return o;
}
IrisOption *iris_make_none(void) {
  IrisOption *o = xmalloc(sizeof(IrisOption));
  o->has_value = 0;
  o->value = NULL;
  return o;
}
int iris_is_some(IrisOption *opt) { return opt ? opt->has_value : 0; }
/* Unwrapping the wrong case panics like `panic`, which flushes stdout first:
 * a bare abort() lost everything a piped program had printed. */
IrisVal *iris_option_unwrap(IrisOption *opt) {
  if (!opt || !opt->has_value)
    iris_panic("unwrap called on none");
  return opt->value;
}

// ---------------------------------------------------------------------------
// Result
// ---------------------------------------------------------------------------

IrisResult *iris_make_ok(IrisVal *val) {
  IrisResult *r = xmalloc(sizeof(IrisResult));
  r->is_ok = 1;
  r->value = val;
  if (val)
    iris_retain(val);
  return r;
}
IrisResult *iris_make_err(IrisVal *val) {
  IrisResult *r = xmalloc(sizeof(IrisResult));
  r->is_ok = 0;
  r->value = val;
  if (val)
    iris_retain(val);
  return r;
}
int iris_is_ok(IrisResult *res) { return res ? res->is_ok : 0; }
IrisVal *iris_result_unwrap(IrisResult *res) {
  if (!res || !res->is_ok) {
    char *text = res ? iris_value_to_str(res->value) : NULL;
    char msg[512];
    snprintf(msg, sizeof(msg), "unwrap called on err: %s",
             text ? text : "unit");
    iris_panic(msg);
  }
  return res->value;
}
IrisVal *iris_result_unwrap_err(IrisResult *res) {
  if (!res || res->is_ok) {
    char *text = res ? iris_value_to_str(res->value) : NULL;
    char msg[512];
    snprintf(msg, sizeof(msg), "unwrap_err called on ok: %s",
             text ? text : "unit");
    iris_panic(msg);
  }
  return res->value;
}

// ---------------------------------------------------------------------------
// List
// ---------------------------------------------------------------------------

/* ---- Collection lock ---------------------------------------------------
 *
 * `iris_list_push` grew the buffer with `xrealloc` and advanced `len++` with no
 * synchronisation at all, so two threads inside a `par for` could lose an
 * update, or one could move the buffer while the other wrote through the stale
 * pointer. That is a data race reachable from ordinary safe IRIS:
 *
 *     par for i in 0..2000 { push(shared, i); }
 *
 * It produced the right answer on every run of an eleven-run probe, which is
 * the most dangerous possible result -- two accidents were hiding it. Every
 * push passes through `iris_retain`, which takes a *global* refcount mutex and
 * serialises most of the window; and `iris_par_for` created one thread per
 * iteration, so on a 2-core box thread startup dominated and overlap was
 * minimal. Both disappear on a larger machine.
 *
 * Each list and each map has a lock of its own, a byte. It is held for a few
 * steps only, and nothing that runs code of the program (a `drop`) or takes
 * another such lock happens meanwhile: old values are released afterwards.
 */
static void thread_yield(void) {
#if defined(_WIN32)
  SwitchToThread();
#elif !defined(__wasm__)
  sched_yield();
#endif
}

static inline int byte_lock_try(uint8_t *lock) {
#if defined(_MSC_VER)
  return _InterlockedExchange8((volatile char *)lock, 1) == 0;
#else
  return __atomic_exchange_n(lock, 1, __ATOMIC_ACQUIRE) == 0;
#endif
}

static void coll_wait(uint8_t *lock) {
  for (int tries = 1;; tries++) {
    if (!IRIS_READ_FLAG(lock) && byte_lock_try(lock))
      return;
    if (tries % 64 == 0)
      thread_yield();
    if (tries >= 65536)
      iris_sleep_ms(1); /* whoever holds it does not get to run */
  }
}
static inline void coll_lock(uint8_t *lock) {
  if (iris_mt_active() && !byte_lock_try(lock))
    coll_wait(lock);
}
static inline void coll_unlock(uint8_t *lock) {
  if (iris_mt_active())
    IRIS_SET_FLAG(lock, 0);
}

// ---------------------------------------------------------------------------
// Transactional speculation
// ---------------------------------------------------------------------------
//
// A frame records the first version of every mutable object touched on the
// current thread. Nested commits transfer those original versions to their
// parent; rollback restores them in reverse order. Whole-file writes are held
// in memory until the outermost commit and reads consult the staged overlay.

typedef enum {
  IRIS_TX_LIST = 1,
  IRIS_TX_MAP = 2,
  IRIS_TX_ATOMIC = 3
} IrisTxKind;

typedef struct IrisTxSnapshot {
  IrisTxKind kind;
  void *target;
  union {
    struct {
      IrisVal **data;
      size_t len;
      size_t cap;
      IrisValChunk *chunks;
      size_t chunk_count;
    } list;
    IrisMap map;
    IrisVal *atomic;
  } before;
  struct IrisTxSnapshot *next;
} IrisTxSnapshot;

typedef struct IrisTxFile {
  char *path;
  char *contents;
  struct IrisTxFile *next;
} IrisTxFile;

typedef struct IrisTxFrame {
  IrisTxSnapshot *snapshots;
  IrisTxFile *files;
  struct IrisTxFrame *parent;
} IrisTxFrame;

static IRIS_THREAD_LOCAL IrisTxFrame *iris_tx_top = NULL;
/* One count for all threads: it is in the names of the files they write. */
static int64_t iris_tx_temp_counter = 0;
static uint64_t iris_tx_next_id(void) {
  return (uint64_t)iris_atom_add_i64(&iris_tx_temp_counter, 1) + 1;
}

static int iris_tx_has_snapshot(IrisTxFrame *frame, IrisTxKind kind,
                                void *target) {
  for (IrisTxSnapshot *s = frame ? frame->snapshots : NULL; s; s = s->next)
    if (s->kind == kind && s->target == target)
      return 1;
  return 0;
}

static int iris_list_is_chunk_ptr(const IrisList *l, const void *ptr) {
  if (!l || !ptr)
    return 0;
  for (const IrisValChunk *c = l->chunks; c; c = c->next) {
    if ((const char *)ptr >= (const char *)&c->items[0] &&
        (const char *)ptr < (const char *)&c->items[c->cap]) {
      return 1;
    }
  }
  return 0;
}

static inline void map_entries_of(IrisMap *m);
static void iris_tx_free_map_entries(IrisMap *map) {
  if (!map || !map->buckets)
    return;
  for (size_t i = 0; i < map->n_buckets; i++) {
    IrisMapEntry *entry = map->buckets[i];
    while (entry) {
      IrisMapEntry *next = entry->next;
      if (entry->val)
        iris_release(entry->val);
      if (entry->key_val)
        iris_release(entry->key_val);
      if (entry->key && entry->key != (char *)(entry + 1))
        xfree(entry->key);
      xfree(entry);
      entry = next;
    }
  }
  xfree(map->buckets);
  map->buckets = NULL;
  map->n_buckets = 0;
  map->len = 0;
}

static void iris_tx_discard_snapshot(IrisTxSnapshot *snapshot) {
  if (!snapshot)
    return;
  if (snapshot->kind == IRIS_TX_LIST) {
    IrisList *target = (IrisList *)snapshot->target;
    for (size_t i = 0; i < snapshot->before.list.len; i++) {
      IrisVal *val =
          snapshot->before.list.data ? snapshot->before.list.data[i] : NULL;
      if (val && !iris_list_is_chunk_ptr(target, val))
        iris_release(val);
    }
    xfree(snapshot->before.list.data);
    snapshot->before.list.data = NULL;
    snapshot->before.list.len = snapshot->before.list.cap = 0;
  } else if (snapshot->kind == IRIS_TX_MAP) {
    iris_tx_free_map_entries(&snapshot->before.map);
  } else if (snapshot->kind == IRIS_TX_ATOMIC) {
    if (snapshot->before.atomic)
      iris_release(snapshot->before.atomic);
  }
  xfree(snapshot);
}

static void iris_tx_restore_snapshot(IrisTxSnapshot *snapshot) {
  if (snapshot->kind == IRIS_TX_LIST) {
    IrisList *target = (IrisList *)snapshot->target;
    coll_lock(&target->lock);
    // 1. Release non-chunk elements added during the transaction
    for (size_t i = snapshot->before.list.len; i < target->len; i++) {
      IrisVal *val = target->data[i];
      if (val && !iris_list_is_chunk_ptr(target, val))
        iris_release(val);
    }
    // 2. Restore modified elements in 0..snapshot_len - 1
    for (size_t i = 0; i < snapshot->before.list.len; i++) {
      IrisVal *old_val =
          snapshot->before.list.data ? snapshot->before.list.data[i] : NULL;
      IrisVal *curr_val = target->data[i];
      if (curr_val != old_val) {
        if (curr_val && !iris_list_is_chunk_ptr(target, curr_val))
          iris_release(curr_val);
        target->data[i] = old_val;
      } else {
        if (old_val && !iris_list_is_chunk_ptr(target, old_val))
          iris_release(old_val);
      }
    }
    // 3. Free any chunks allocated during this transaction
    IrisValChunk *c = target->chunks;
    while (c && c != snapshot->before.list.chunks) {
      IrisValChunk *next = c->next;
      xfree(c);
      c = next;
    }
    target->chunks = snapshot->before.list.chunks;
    if (target->chunks) {
      target->chunks->count = snapshot->before.list.chunk_count;
    }
    target->len = snapshot->before.list.len;
    xfree(snapshot->before.list.data);
    snapshot->before.list.data = NULL;
    snapshot->before.list.len = snapshot->before.list.cap = 0;
    coll_unlock(&target->lock);
  } else if (snapshot->kind == IRIS_TX_MAP) {
    IrisMap *target = (IrisMap *)snapshot->target;
    coll_lock(&target->lock);
    iris_tx_free_map_entries(target);
    snapshot->before.map.lock = target->lock; /* it is still held */
    snapshot->before.map.was_flat = target->was_flat;
    *target = snapshot->before.map;
    snapshot->before.map.buckets = NULL;
    snapshot->before.map.n_buckets = snapshot->before.map.len = 0;
    coll_unlock(&target->lock);
  } else if (snapshot->kind == IRIS_TX_ATOMIC) {
    IrisAtomic *target = (IrisAtomic *)snapshot->target;
    if (target->plain) {
      iris_atomic_store_i64(target, iris_unbox_i64(snapshot->before.atomic));
      iris_tx_discard_snapshot(snapshot);
      return;
    }
    pthread_mutex_lock(&target->mu);
    if (target->val)
      iris_release(target->val);
    target->val = snapshot->before.atomic;
    snapshot->before.atomic = NULL;
    pthread_mutex_unlock(&target->mu);
  }
  iris_tx_discard_snapshot(snapshot);
}

static void iris_tx_record_list(IrisList *list) {
  if (!iris_tx_top || !list ||
      iris_tx_has_snapshot(iris_tx_top, IRIS_TX_LIST, list))
    return;
  iris_list_ensure_boxed(list);
  IrisTxSnapshot *snapshot = xcalloc(1, sizeof(*snapshot));
  snapshot->kind = IRIS_TX_LIST;
  snapshot->target = list;
  coll_lock(&list->lock);
  snapshot->before.list.len = list->len;
  snapshot->before.list.cap = list->cap;
  snapshot->before.list.chunks = list->chunks;
  snapshot->before.list.chunk_count = list->chunks ? list->chunks->count : 0;
  if (list->len > 0) {
    snapshot->before.list.data = xmalloc(sizeof(IrisVal *) * list->len);
    for (size_t i = 0; i < list->len; i++) {
      IrisVal *val = list->data[i];
      snapshot->before.list.data[i] = val;
      if (val && !iris_list_is_chunk_ptr(list, val))
        iris_retain(val);
    }
  } else {
    snapshot->before.list.data = NULL;
  }
  coll_unlock(&list->lock);
  snapshot->next = iris_tx_top->snapshots;
  iris_tx_top->snapshots = snapshot;
}

static void iris_tx_record_map(IrisMap *map) {
  if (!iris_tx_top || !map ||
      iris_tx_has_snapshot(iris_tx_top, IRIS_TX_MAP, map))
    return;
  map_entries_of(map);
  IrisTxSnapshot *snapshot = xcalloc(1, sizeof(*snapshot));
  snapshot->kind = IRIS_TX_MAP;
  snapshot->target = map;
  coll_lock(&map->lock);
  snapshot->before.map.n_buckets = map->n_buckets;
  snapshot->before.map.len = map->len;
  snapshot->before.map.key_order = map->key_order;
  snapshot->before.map.buckets =
      xcalloc(map->n_buckets, sizeof(IrisMapEntry *));
  for (size_t i = 0; i < map->n_buckets; i++) {
    IrisMapEntry **tail = &snapshot->before.map.buckets[i];
    for (IrisMapEntry *entry = map->buckets[i]; entry; entry = entry->next) {
      IrisMapEntry *copy = xcalloc(1, sizeof(*copy));
      copy->key = xstrdup(entry->key);
      copy->hash = entry->hash;
      copy->has_number = entry->has_number;
      copy->number = entry->number;
      copy->is_inline_i64 = entry->is_inline_i64;
      copy->inline_i64 = entry->inline_i64;
      copy->val = entry->val;
      if (copy->val)
        iris_retain(copy->val);
      copy->key_val = entry->key_val;
      if (copy->key_val)
        iris_retain(copy->key_val);
      *tail = copy;
      tail = &copy->next;
    }
  }
  coll_unlock(&map->lock);
  snapshot->next = iris_tx_top->snapshots;
  iris_tx_top->snapshots = snapshot;
}

static int64_t atomic_number(IrisAtomic *a) {
#if defined(_MSC_VER)
  return iris_atom_load_i64(&a->number);
#else
  return __atomic_load_n(&a->number, __ATOMIC_SEQ_CST);
#endif
}

static void iris_tx_record_atomic(IrisAtomic *atomic) {
  if (!iris_tx_top || !atomic ||
      iris_tx_has_snapshot(iris_tx_top, IRIS_TX_ATOMIC, atomic))
    return;
  IrisTxSnapshot *snapshot = xcalloc(1, sizeof(*snapshot));
  snapshot->kind = IRIS_TX_ATOMIC;
  snapshot->target = atomic;
  pthread_mutex_lock(&atomic->mu);
  snapshot->before.atomic =
      atomic->plain ? iris_box_i64(atomic_number(atomic)) : atomic->val;
  if (snapshot->before.atomic)
    iris_retain(snapshot->before.atomic);
  pthread_mutex_unlock(&atomic->mu);
  snapshot->next = iris_tx_top->snapshots;
  iris_tx_top->snapshots = snapshot;
}

static void iris_tx_free_files(IrisTxFile *file) {
  while (file) {
    IrisTxFile *next = file->next;
    xfree(file->path);
    xfree(file->contents);
    xfree(file);
    file = next;
  }
}

static void iris_tx_restore_frame(IrisTxFrame *frame) {
  IrisTxSnapshot *snapshot = frame->snapshots;
  while (snapshot) {
    IrisTxSnapshot *next = snapshot->next;
    iris_tx_restore_snapshot(snapshot);
    snapshot = next;
  }
  iris_tx_free_files(frame->files);
  xfree(frame);
}

int64_t iris_transaction_begin(void) {
  IrisTxFrame *frame = xcalloc(1, sizeof(*frame));
  frame->parent = iris_tx_top;
  iris_tx_top = frame;
  iris_atom_add_i64(&iris_tx_global_depth, 1);
  return 1;
}

int64_t iris_transaction_depth(void) {
  int64_t depth = 0;
  for (IrisTxFrame *frame = iris_tx_top; frame; frame = frame->parent)
    depth++;
  return depth;
}

int64_t iris_transaction_rollback(void) {
  if (!iris_tx_top)
    return 0;
  IrisTxFrame *frame = iris_tx_top;
  iris_tx_top = frame->parent;
  iris_tx_restore_frame(frame);
  iris_atom_add_i64(&iris_tx_global_depth, -1);
  return 1;
}

static const char *iris_tx_staged_read(const char *path) {
  for (IrisTxFrame *frame = iris_tx_top; frame; frame = frame->parent)
    for (IrisTxFile *file = frame->files; file; file = file->next)
      if (strcmp(file->path, path) == 0)
        return file->contents;
  return NULL;
}

static int iris_tx_stage_write(const char *path, const char *contents) {
  if (!iris_tx_top)
    return 0;
  for (IrisTxFile *file = iris_tx_top->files; file; file = file->next) {
    if (strcmp(file->path, path) == 0) {
      xfree(file->contents);
      file->contents = xstrdup(contents);
      return 1;
    }
  }
  IrisTxFile *file = xcalloc(1, sizeof(*file));
  file->path = xstrdup(path);
  file->contents = xstrdup(contents);
  file->next = iris_tx_top->files;
  iris_tx_top->files = file;
  return 1;
}

/* On Windows a file that someone has open cannot be replaced. A search index,
 * an editor or a virus check opens a new file for a moment: about two seconds
 * of trying again get past that. */
static int iris_tx_replace_file(const char *temp, const char *destination) {
#if defined(_WIN32)
  for (DWORD wait = 1;; wait *= 2) {
    if (MoveFileExA(temp, destination,
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH))
      return 1;
    DWORD error = GetLastError();
    if (wait > 1024 ||
        (error != ERROR_ACCESS_DENIED && error != ERROR_SHARING_VIOLATION &&
         error != ERROR_LOCK_VIOLATION))
      return 0;
    Sleep(wait);
  }
#else
  return rename(temp, destination) == 0;
#endif
}

typedef struct IrisTxWalEntry {
  int existed;
  char *dest;
  char *new_path;
  char *bak_path;
} IrisTxWalEntry;

static int iris_tx_flush_and_close(FILE *f) {
  if (!f)
    return 0;
  int ok = fflush(f) == 0;
#if defined(_WIN32)
  int fd = _fileno(f);
  if (fd >= 0 && _commit(fd) != 0)
    ok = 0;
#elif !defined(__wasm__)
  int fd = fileno(f);
  if (fd >= 0)
    (void)fsync(fd);
#endif
  if (fclose(f) != 0)
    ok = 0;
  return ok;
}

static int iris_tx_write_synced(const char *path, const void *data,
                                size_t len) {
  FILE *f = fopen(path, "wb");
  if (!f)
    return 0;
  size_t written = len > 0 ? fwrite(data, 1, len, f) : 0;
  int ok = iris_tx_flush_and_close(f);
  return ok && written == len;
}

static void iris_tx_sync_parent_dir(const char *path) {
#if !defined(_WIN32) && !defined(__wasm__)
  const char *slash = strrchr(path, '/');
  char *dir = NULL;
  if (slash) {
    size_t len = (size_t)(slash - path);
    if (len == 0) {
      dir = xstrdup("/");
    } else {
      dir = xmalloc(len + 1);
      memcpy(dir, path, len);
      dir[len] = '\0';
    }
  } else {
    dir = xstrdup(".");
  }
  int dfd = open(dir, O_RDONLY);
  if (dfd >= 0) {
    (void)fsync(dfd);
    close(dfd);
  }
  xfree(dir);
#else
  (void)path;
#endif
}

static int iris_tx_path_state(const char *path, int *out_exists,
                              int *out_is_dir) {
#if defined(_WIN32)
  DWORD attr = GetFileAttributesA(path);
  if (attr == INVALID_FILE_ATTRIBUTES) {
    DWORD err = GetLastError();
    if (err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND) {
      *out_exists = 0;
      *out_is_dir = 0;
      return 1;
    }
    return 0;
  }
  *out_exists = 1;
  *out_is_dir = (attr & FILE_ATTRIBUTE_DIRECTORY) != 0 ? 1 : 0;
  return 1;
#else
  struct stat st;
#if defined(__wasm__)
  if (stat(path, &st) != 0) {
#else
  if (lstat(path, &st) != 0) {
#endif
    if (errno == ENOENT) {
      *out_exists = 0;
      *out_is_dir = 0;
      return 1;
    }
    return 0;
  }
  *out_exists = 1;
  *out_is_dir = S_ISDIR(st.st_mode) ? 1 : 0;
  return 1;
#endif
}

static int iris_tx_copy_synced(const char *src, const char *dst) {
  FILE *in = fopen(src, "rb");
  if (!in)
    return 0;
  FILE *out = fopen(dst, "wb");
  if (!out) {
    fclose(in);
    return 0;
  }
  char buf[8192];
  int ok = 1;
  for (;;) {
    size_t n = fread(buf, 1, sizeof(buf), in);
    if (n > 0) {
      if (fwrite(buf, 1, n, out) != n) {
        ok = 0;
        break;
      }
    }
    if (n < sizeof(buf)) {
      if (ferror(in))
        ok = 0;
      break;
    }
  }
  fclose(in);
  if (!iris_tx_flush_and_close(out))
    ok = 0;
  if (!ok)
    remove(dst);
  return ok;
}

static void iris_tx_split_dir_base(const char *path, char **out_dir_prefix,
                                   const char **out_base) {
  const char *s1 = strrchr(path, '/');
  const char *s2 = strrchr(path, '\\');
  const char *sep = (!s1 || (s2 && s2 > s1)) ? s2 : s1;
  if (sep) {
    size_t plen = (size_t)(sep - path + 1);
    *out_dir_prefix = xmalloc(plen + 1);
    memcpy(*out_dir_prefix, path, plen);
    (*out_dir_prefix)[plen] = '\0';
    *out_base = sep + 1;
  } else {
    *out_dir_prefix = xstrdup("");
    *out_base = path;
  }
}

static char *iris_tx_sibling_path(const char *dest, const char *tag,
                                  unsigned long pid, uint64_t txid,
                                  size_t idx) {
  char *dir_prefix = NULL;
  const char *base = NULL;
  iris_tx_split_dir_base(dest, &dir_prefix, &base);
  size_t cap = strlen(dir_prefix) + strlen(base) + 96;
  char *out = xmalloc(cap);
  snprintf(out, cap, "%s.%s.iris-txn-%s-%lu-%" PRIu64 "-%zu", dir_prefix, base,
           tag, pid, txid, idx);
  xfree(dir_prefix);
  return out;
}

static char *iris_tx_wal_path_for(const char *first_dest, unsigned long pid,
                                  uint64_t txid) {
  char *dir_prefix = NULL;
  const char *base = NULL;
  iris_tx_split_dir_base(first_dest, &dir_prefix, &base);
  size_t cap = strlen(dir_prefix) + 80;
  char *out = xmalloc(cap);
  snprintf(out, cap, "%s.iris-txn-%lu-%" PRIu64 ".wal", dir_prefix, pid, txid);
  xfree(dir_prefix);
  return out;
}

static char *iris_tx_hex_encode(const char *s) {
  static const char HEX[] = "0123456789abcdef";
  size_t len = strlen(s);
  char *out = xmalloc(len * 2 + 1);
  for (size_t i = 0; i < len; i++) {
    unsigned char c = (unsigned char)s[i];
    out[i * 2] = HEX[(c >> 4) & 0x0f];
    out[i * 2 + 1] = HEX[c & 0x0f];
  }
  out[len * 2] = '\0';
  return out;
}

static int iris_tx_hex_val(char c) {
  if (c >= '0' && c <= '9')
    return c - '0';
  if (c >= 'a' && c <= 'f')
    return 10 + (c - 'a');
  if (c >= 'A' && c <= 'F')
    return 10 + (c - 'A');
  return -1;
}

static char *iris_tx_hex_decode(const char *hex, size_t len) {
  if (len % 2 != 0)
    return NULL;
  size_t out_len = len / 2;
  char *out = xmalloc(out_len + 1);
  for (size_t i = 0; i < out_len; i++) {
    int hi = iris_tx_hex_val(hex[i * 2]);
    int lo = iris_tx_hex_val(hex[i * 2 + 1]);
    if (hi < 0 || lo < 0) {
      xfree(out);
      return NULL;
    }
    out[i] = (char)((hi << 4) | lo);
  }
  out[out_len] = '\0';
  return out;
}

static int iris_tx_write_wal(const char *wal_path, const char *state,
                             const IrisTxWalEntry *entries, size_t count) {
  size_t cap = 256;
  for (size_t i = 0; i < count; i++) {
    cap += (strlen(entries[i].dest) + strlen(entries[i].new_path) +
            strlen(entries[i].bak_path)) *
               2 +
           32;
  }
  char *buf = xmalloc(cap);
  int n =
      snprintf(buf, cap, "IRIS_TX_WAL/1\nstate=%s\ncount=%zu\n", state, count);
  if (n < 0 || (size_t)n >= cap) {
    xfree(buf);
    return 0;
  }
  size_t pos = (size_t)n;
  for (size_t i = 0; i < count; i++) {
    char *h_dest = iris_tx_hex_encode(entries[i].dest);
    char *h_new = iris_tx_hex_encode(entries[i].new_path);
    char *h_bak = iris_tx_hex_encode(entries[i].bak_path);
    int wrote = snprintf(buf + pos, cap - pos, "entry=%d|%s|%s|%s\n",
                         entries[i].existed ? 1 : 0, h_dest, h_new, h_bak);
    xfree(h_dest);
    xfree(h_new);
    xfree(h_bak);
    if (wrote < 0 || pos + (size_t)wrote >= cap) {
      xfree(buf);
      return 0;
    }
    pos += (size_t)wrote;
  }
  size_t tmp_cap = strlen(wal_path) + 8;
  char *tmp_path = xmalloc(tmp_cap);
  snprintf(tmp_path, tmp_cap, "%s.tmp", wal_path);
  int ok = iris_tx_write_synced(tmp_path, buf, pos) &&
           iris_tx_replace_file(tmp_path, wal_path);
  if (!ok)
    remove(tmp_path);
  iris_tx_sync_parent_dir(wal_path);
  xfree(tmp_path);
  xfree(buf);
  return ok;
}

static void iris_tx_rollback_entries(const IrisTxWalEntry *entries,
                                     size_t count) {
  for (size_t i = count; i > 0; i--) {
    const IrisTxWalEntry *e = &entries[i - 1];
    if (e->existed) {
      int exists = 0, is_dir = 0;
      if (iris_tx_path_state(e->bak_path, &exists, &is_dir) && exists &&
          !is_dir) {
        (void)iris_tx_replace_file(e->bak_path, e->dest);
        iris_tx_sync_parent_dir(e->dest);
      }
    } else {
      remove(e->dest);
      iris_tx_sync_parent_dir(e->dest);
    }
  }
}

static void iris_tx_free_wal_entries(IrisTxWalEntry *entries, size_t count) {
  if (!entries)
    return;
  for (size_t i = 0; i < count; i++) {
    xfree(entries[i].dest);
    xfree(entries[i].new_path);
    xfree(entries[i].bak_path);
  }
  xfree(entries);
}

static void iris_tx_cleanup_wal_artifacts(const char *wal_path,
                                          IrisTxWalEntry *entries,
                                          size_t count) {
  for (size_t i = 0; i < count; i++) {
    if (entries[i].new_path)
      remove(entries[i].new_path);
    if (entries[i].bak_path)
      remove(entries[i].bak_path);
  }
  if (wal_path) {
    remove(wal_path);
    size_t tmp_cap = strlen(wal_path) + 8;
    char *tmp_path = xmalloc(tmp_cap);
    snprintf(tmp_path, tmp_cap, "%s.tmp", wal_path);
    remove(tmp_path);
    xfree(tmp_path);
    iris_tx_sync_parent_dir(wal_path);
  }
  iris_tx_free_wal_entries(entries, count);
}

static void iris_tx_discard_frame_snapshots(IrisTxFrame *frame) {
  while (frame->snapshots) {
    IrisTxSnapshot *next = frame->snapshots->next;
    iris_tx_discard_snapshot(frame->snapshots);
    frame->snapshots = next;
  }
  iris_tx_free_files(frame->files);
  xfree(frame);
}

int64_t iris_transaction_commit(void) {
  if (!iris_tx_top)
    return 0;
  IrisTxFrame *frame = iris_tx_top;
  iris_tx_top = frame->parent;
  iris_atom_add_i64(&iris_tx_global_depth, -1);

  if (iris_tx_top) {
    IrisTxSnapshot *snapshot = frame->snapshots;
    while (snapshot) {
      IrisTxSnapshot *next = snapshot->next;
      if (iris_tx_has_snapshot(iris_tx_top, snapshot->kind, snapshot->target)) {
        iris_tx_discard_snapshot(snapshot);
      } else {
        snapshot->next = iris_tx_top->snapshots;
        iris_tx_top->snapshots = snapshot;
      }
      snapshot = next;
    }
    for (IrisTxFile *file = frame->files; file; file = file->next)
      iris_tx_stage_write(file->path, file->contents);
    iris_tx_free_files(frame->files);
    xfree(frame);
    return 1;
  }

  size_t count = 0;
  for (IrisTxFile *file = frame->files; file; file = file->next)
    count++;
  if (count == 0) {
    iris_tx_discard_frame_snapshots(frame);
    return 1;
  }

  // Phase 0: Enforce sandbox security & path validity before creating any
  // files.
  IrisTxFile **ordered = xcalloc(count, sizeof(IrisTxFile *));
  size_t fill = 0;
  for (IrisTxFile *file = frame->files; file; file = file->next) {
    ordered[fill++] = file;
    int64_t len = file->contents ? (int64_t)strlen(file->contents) : 0;
    iris_sandbox_require_fs_write_bytes(file->path, len);
  }

#ifdef _WIN32
  unsigned long pid = (unsigned long)GetCurrentProcessId();
#else
  unsigned long pid = (unsigned long)getpid();
#endif
  uint64_t txid = iris_tx_next_id();

  IrisTxWalEntry *entries = xcalloc(count, sizeof(IrisTxWalEntry));
  for (size_t i = 0; i < count; i++) {
    IrisTxFile *file = ordered[i];
    char *dir_prefix = NULL;
    const char *base = NULL;
    iris_tx_split_dir_base(file->path, &dir_prefix, &base);
    int has_name = base && *base != '\0';
    xfree(dir_prefix);

    int exists = 0, is_dir = 0;
    if (!has_name || !iris_tx_path_state(file->path, &exists, &is_dir) ||
        is_dir) {
      xfree(ordered);
      iris_tx_cleanup_wal_artifacts(NULL, entries, count);
      iris_tx_restore_frame(frame);
      return 0;
    }
    entries[i].dest = xstrdup(file->path);
    entries[i].new_path = iris_tx_sibling_path(file->path, "new", pid, txid, i);
    entries[i].bak_path = iris_tx_sibling_path(file->path, "bak", pid, txid, i);
    entries[i].existed = exists;
  }

  // Phase 1: Stage and sync all `.new` temporary files.
  for (size_t i = 0; i < count; i++) {
    size_t len = ordered[i]->contents ? strlen(ordered[i]->contents) : 0;
    if (!iris_tx_write_synced(entries[i].new_path,
                              ordered[i]->contents ? ordered[i]->contents : "",
                              len)) {
      xfree(ordered);
      iris_tx_cleanup_wal_artifacts(NULL, entries, count);
      iris_tx_restore_frame(frame);
      return 0;
    }
  }
  xfree(ordered);

  // Phase 2: Snapshot pre-existing originals into synced `.bak` copies.
  for (size_t i = 0; i < count; i++) {
    if (entries[i].existed) {
      if (!iris_tx_copy_synced(entries[i].dest, entries[i].bak_path)) {
        iris_tx_cleanup_wal_artifacts(NULL, entries, count);
        iris_tx_restore_frame(frame);
        return 0;
      }
    }
  }

  // Phase 3 & 4: Persist `PREPARED` WAL, then transition to `COMMITTING`.
  char *wal_path = iris_tx_wal_path_for(entries[0].dest, pid, txid);
  if (!iris_tx_write_wal(wal_path, "PREPARED", entries, count) ||
      !iris_tx_write_wal(wal_path, "COMMITTING", entries, count)) {
    iris_tx_cleanup_wal_artifacts(wal_path, entries, count);
    xfree(wal_path);
    iris_tx_restore_frame(frame);
    return 0;
  }

  // Phase 5: Replace destinations; roll back all already-replaced files on
  // error.
  for (size_t i = 0; i < count; i++) {
    if (!iris_tx_replace_file(entries[i].new_path, entries[i].dest)) {
      iris_tx_rollback_entries(entries, i);
      iris_tx_cleanup_wal_artifacts(wal_path, entries, count);
      xfree(wal_path);
      iris_tx_restore_frame(frame);
      return 0;
    }
    iris_tx_sync_parent_dir(entries[i].dest);
  }

  // Phase 6: Finalize `COMMITTED` WAL before deleting backups/WAL.
  if (!iris_tx_write_wal(wal_path, "COMMITTED", entries, count)) {
    iris_tx_rollback_entries(entries, count);
    iris_tx_cleanup_wal_artifacts(wal_path, entries, count);
    xfree(wal_path);
    iris_tx_restore_frame(frame);
    return 0;
  }
  iris_tx_cleanup_wal_artifacts(wal_path, entries, count);
  xfree(wal_path);

  iris_tx_discard_frame_snapshots(frame);
  return 1;
}

static int iris_tx_recover_single_wal(const char *wal_path) {
  FILE *f = fopen(wal_path, "rb");
  if (!f)
    return 0;
  fseek(f, 0, SEEK_END);
  long fsz = ftell(f);
  fseek(f, 0, SEEK_SET);
  if (fsz <= 0 || fsz > 16 * 1024 * 1024) {
    fclose(f);
    return 0;
  }
  char *text = xmalloc((size_t)fsz + 1);
  size_t got = fread(text, 1, (size_t)fsz, f);
  fclose(f);
  text[got] = '\0';

  char *cursor = text;
  char *line = cursor;
  char *nl = strchr(cursor, '\n');
  if (!nl) {
    xfree(text);
    return 0;
  }
  *nl = '\0';
  size_t l0 = strlen(line);
  if (l0 > 0 && line[l0 - 1] == '\r')
    line[l0 - 1] = '\0';
  if (strcmp(line, "IRIS_TX_WAL/1") != 0) {
    xfree(text);
    return 0;
  }

  cursor = nl + 1;
  nl = strchr(cursor, '\n');
  if (!nl) {
    xfree(text);
    return 0;
  }
  *nl = '\0';
  size_t l1 = strlen(cursor);
  if (l1 > 0 && cursor[l1 - 1] == '\r')
    cursor[l1 - 1] = '\0';
  if (strncmp(cursor, "state=", 6) != 0) {
    xfree(text);
    return 0;
  }
  char *state = xstrdup(cursor + 6);

  cursor = nl + 1;
  nl = strchr(cursor, '\n');
  if (!nl) {
    xfree(state);
    xfree(text);
    return 0;
  }
  *nl = '\0';
  if (strncmp(cursor, "count=", 6) != 0) {
    xfree(state);
    xfree(text);
    return 0;
  }
  unsigned long long count_ll = strtoull(cursor + 6, NULL, 10);
  size_t count = (size_t)count_ll;
  if (count == 0 || count > 65536) {
    xfree(state);
    xfree(text);
    return 0;
  }

  IrisTxWalEntry *entries = xcalloc(count, sizeof(IrisTxWalEntry));
  size_t idx = 0;
  cursor = nl + 1;
  while (*cursor && idx < count) {
    char *next = strchr(cursor, '\n');
    if (next)
      *next = '\0';
    size_t elen = strlen(cursor);
    if (elen > 0 && cursor[elen - 1] == '\r')
      cursor[--elen] = '\0';
    if (*cursor == '\0') {
      if (!next)
        break;
      cursor = next + 1;
      continue;
    }
    if (strncmp(cursor, "entry=", 6) != 0)
      break;
    const char *p = cursor + 6;
    const char *sep1 = strchr(p, '|');
    const char *sep2 = sep1 ? strchr(sep1 + 1, '|') : NULL;
    const char *sep3 = sep2 ? strchr(sep2 + 1, '|') : NULL;
    if (!sep1 || !sep2 || !sep3 || strchr(sep3 + 1, '|') != NULL)
      break;
    if ((size_t)(sep1 - p) != 1 || (p[0] != '0' && p[0] != '1'))
      break;
    entries[idx].existed = (p[0] == '1');
    entries[idx].dest =
        iris_tx_hex_decode(sep1 + 1, (size_t)(sep2 - (sep1 + 1)));
    entries[idx].new_path =
        iris_tx_hex_decode(sep2 + 1, (size_t)(sep3 - (sep2 + 1)));
    entries[idx].bak_path = iris_tx_hex_decode(sep3 + 1, strlen(sep3 + 1));
    if (!entries[idx].dest || !entries[idx].new_path || !entries[idx].bak_path)
      break;
    iris_sandbox_require_fs_write(entries[idx].dest);
    idx++;
    if (!next)
      break;
    cursor = next + 1;
  }
  xfree(text);
  if (idx != count ||
      (strcmp(state, "PREPARED") != 0 && strcmp(state, "COMMITTING") != 0 &&
       strcmp(state, "COMMITTED") != 0)) {
    iris_tx_free_wal_entries(entries, count);
    xfree(state);
    return 0;
  }
  if (strcmp(state, "COMMITTING") == 0) {
    iris_tx_rollback_entries(entries, count);
  }
  xfree(state);
  iris_tx_cleanup_wal_artifacts(wal_path, entries, count);
  return 1;
}

static int iris_tx_is_wal_filename(const char *name) {
  size_t len = strlen(name);
  return len > 14 && strncmp(name, ".iris-txn-", 10) == 0 &&
         strcmp(name + len - 4, ".wal") == 0;
}

int64_t iris_transaction_recover(const char *dir) {
  const char *target = (dir && *dir) ? dir : ".";
  iris_sandbox_require_fs_write(target);
  int exists = 0, is_dir = 0;
  if (!iris_tx_path_state(target, &exists, &is_dir))
    return -1;
  if (!exists)
    return 0;
  if (!is_dir)
    return -1;

  int64_t recovered = 0;
  size_t tlen = strlen(target);
#if defined(_WIN32)
  size_t pat_cap = tlen + 24;
  char *pattern = xmalloc(pat_cap);
  int trailing =
      (tlen > 0 && (target[tlen - 1] == '/' || target[tlen - 1] == '\\'));
  snprintf(pattern, pat_cap, "%s%s.iris-txn-*.wal", target,
           trailing ? "" : "\\");
  WIN32_FIND_DATAW ffd;
  char name[1024];
  HANDLE h = win_find(pattern, &ffd);
  xfree(pattern);
  if (h != INVALID_HANDLE_VALUE) {
    do {
      win_fit(ffd.cFileName, name, sizeof(name));
      if ((ffd.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0 &&
          iris_tx_is_wal_filename(name)) {
        size_t wcap = tlen + strlen(name) + 4;
        char *wal_path = xmalloc(wcap);
        snprintf(wal_path, wcap, "%s%s%s", target, trailing ? "" : "\\", name);
        if (iris_tx_recover_single_wal(wal_path))
          recovered++;
        xfree(wal_path);
      }
    } while (FindNextFileW(h, &ffd));
    FindClose(h);
  }
#else
  DIR *d = opendir(target);
  if (!d)
    return -1;
  int trailing = (tlen > 0 && target[tlen - 1] == '/');
  struct dirent *ent;
  while ((ent = readdir(d)) != NULL) {
    if (iris_tx_is_wal_filename(ent->d_name)) {
      size_t wcap = tlen + strlen(ent->d_name) + 4;
      char *wal_path = xmalloc(wcap);
      snprintf(wal_path, wcap, "%s%s%s", target, trailing ? "" : "/",
               ent->d_name);
      if (iris_tx_recover_single_wal(wal_path))
        recovered++;
      xfree(wal_path);
    }
  }
  closedir(d);
#endif
  return recovered;
}

IrisList *iris_list_new(void) { return xcalloc(1, sizeof(IrisList)); }
static int iris_tag_is_scalar(int32_t tag) {
  return tag == IRIS_TAG_I64 || tag == IRIS_TAG_I32 || tag == IRIS_TAG_F64 ||
         tag == IRIS_TAG_F32 || tag == IRIS_TAG_BOOL || tag == IRIS_TAG_UNIT ||
         tag == IRIS_TAG_U64;
}

/* A slot in `l`'s own chunk arena. Starts at 16 entries and grows 4x up to
 * 1024 so tiny lists (e.g. 2-4 floats) do not pin 16 KB chunks. */
static IrisVal *iris_list_arena_slot(IrisList *l) {
  if (!l->chunks || l->chunks->count >= l->chunks->cap) {
    size_t next_cap = l->chunks ? l->chunks->cap * 4 : 16;
    if (next_cap > 1024)
      next_cap = 1024;
    IrisValChunk *c = (IrisValChunk *)xmalloc(sizeof(IrisValChunk) +
                                              sizeof(IrisVal) * next_cap);
    c->count = 0;
    c->cap = next_cap;
    c->next = l->chunks;
    l->chunks = c;
  }
  IrisVal *slot = &l->chunks->items[l->chunks->count++];
  slot->vflags = IRIS_VFLAG_ARENA;
  return slot;
}

/* A scalar that lives inside another list's arena (`push_i64` stores values
 * there) is not an object of its own: copy it into this list's arena. Sharing
 * the pointer made list_slice, list_concat and every other copy hold
 * pointers into memory the source list frees, and retaining them made them
 * look separately owned. */
static int iris_needs_arena_copy(const IrisVal *val) {
  return !iris_is_immediate_tag(val) && iris_tag_is_scalar(val->tag) &&
         (val->vflags & IRIS_VFLAG_ARENA) != 0;
}

/* Reading a list or a map can give a number in it a box of its own, and
 * several threads may read one list at the same time (`par for`). One of them
 * makes the boxes. */
static pthread_mutex_t boxing_mu = PTHREAD_MUTEX_INITIALIZER;

/* Where a list keeps its plain numbers: the heap, or a file (`mapped`). */
static void list_free_numbers(IrisList *l) {
#ifdef _WIN32
  if (l->mapped) {
    UnmapViewOfFile(l->raw_data);
    l->mapped = 0;
    l->raw_data = NULL;
    return;
  }
#endif
  xfree(l->raw_data);
  l->raw_data = NULL;
}

static void list_resize_numbers(IrisList *l, size_t bytes, size_t used) {
  if (!l->mapped) {
    l->raw_data = xrealloc(l->raw_data, bytes);
    return;
  }
  void *own = xmalloc(bytes);
  memcpy(own, l->raw_data, used);
  list_free_numbers(l);
  l->raw_data = own;
}

static void iris_list_box_numbers(IrisList *l) {
  uint8_t kind = l->elem_kind;
  void *raw = l->raw_data;
  size_t len = l->len;
  size_t cap = len > 8 ? len : 8;
  IrisVal **boxed = (IrisVal **)xmalloc(sizeof(IrisVal *) * cap);
  for (size_t i = 0; i < len; i++) {
    IrisVal *slot = iris_list_arena_slot(l);
    if (kind == 1) {
      slot->tag = IRIS_TAG_I64;
      slot->i64 = ((const int64_t *)raw)[i];
    } else if (kind == 3) {
      slot->tag = IRIS_TAG_I64;
      slot->i64 = ((const uint8_t *)raw)[i];
    } else {
      slot->tag = IRIS_TAG_F64;
      slot->f64 = ((const double *)raw)[i];
    }
    boxed[i] = slot;
  }
  l->data = boxed;
  l->cap = cap;
  if (!iris_mt_active()) {
    list_free_numbers(l);
  } /* else another thread may be reading the numbers: they go with the list */
  IRIS_SET_FLAG(&l->elem_kind, 0);
}

static void iris_list_ensure_boxed(IrisList *l) {
  if (!l || IRIS_READ_FLAG(&l->elem_kind) == 0)
    return;
  if (!iris_mt_active()) {
    iris_list_box_numbers(l);
    return;
  }
  pthread_mutex_lock(&boxing_mu);
  if (l->elem_kind != 0)
    iris_list_box_numbers(l);
  pthread_mutex_unlock(&boxing_mu);
}

/* An empty list is about to hold plain numbers again. */
static void iris_list_start_numbers(IrisList *l, uint8_t kind, size_t cap,
                                    void *storage) {
  xfree(l->data);
  l->data = NULL;
  list_free_numbers(l);
  l->raw_data = storage;
  l->cap = cap;
  l->elem_kind = kind;
}

void iris_list_push(IrisList *l, IrisVal *val) {
  iris_tx_record_list(l);
  iris_list_ensure_boxed(l);
  if (iris_needs_arena_copy(val)) {
    if (iris_tx_top)
      coll_lock(&l->lock);
    if (l->len == l->cap) {
      l->cap = l->cap ? l->cap * 2 : 8;
      l->data = xrealloc(l->data, sizeof(IrisVal *) * l->cap);
    }
    IrisVal *slot = iris_list_arena_slot(l);
    *slot = *val;
    l->data[l->len++] = slot;
    if (iris_tx_top)
      coll_unlock(&l->lock);
    return;
  }
  if (!iris_tx_top) {
    if (l->len == l->cap) {
      l->cap = l->cap ? l->cap * 2 : 8;
      l->data = xrealloc(l->data, sizeof(IrisVal *) * l->cap);
    }
    if (val)
      iris_retain(val);
    l->data[l->len++] = val;
    return;
  }
  coll_lock(&l->lock);
  if (l->len == l->cap) {
    l->cap = l->cap ? l->cap * 2 : 8;
    l->data = xrealloc(l->data, sizeof(IrisVal *) * l->cap);
  }
  if (val)
    iris_retain(val);
  l->data[l->len++] = val;
  coll_unlock(&l->lock);
}
/* Scalar lists often hold short shapes and coordinates. Keep their first
 * buffer small, then rejoin the usual growth sequence at sixteen entries. */
enum { IRIS_SMALL_LIST_CAP = 4 };
/* Keep growth, boxing and transaction logging out of the scalar append path. */
#if defined(_MSC_VER)
#define IRIS_LIST_SLOW __declspec(noinline)
#elif defined(__GNUC__)
#define IRIS_LIST_SLOW __attribute__((noinline))
#else
#define IRIS_LIST_SLOW
#endif
static IRIS_LIST_SLOW void list_push_i64_slow(IrisList *l, int64_t val) {
  if (!iris_tx_top && l) {
    if (l->len == 0 && l->elem_kind == 0 && !l->chunks) {
      iris_list_start_numbers(l, 1, IRIS_SMALL_LIST_CAP,
                              xmalloc(sizeof(int64_t) * IRIS_SMALL_LIST_CAP));
    }
    if (l->elem_kind == 1) {
      if (l->len == l->cap) {
        l->cap = l->cap < 16 ? 16 : l->cap * 2;
        l->raw_data = xrealloc(l->raw_data, sizeof(int64_t) * l->cap);
      }
      ((int64_t *)l->raw_data)[l->len++] = val;
      return;
    }
  }
  iris_tx_record_list(l);
  iris_list_ensure_boxed(l);
  if (l->len == l->cap) {
    l->cap = l->cap ? l->cap * 2 : 8;
    l->data = xrealloc(l->data, sizeof(IrisVal *) * l->cap);
  }
  IrisVal *r = iris_list_arena_slot(l);
  r->tag = IRIS_TAG_I64;
  r->i64 = val;
  l->data[l->len++] = r;
}
void iris_list_push_i64(IrisList *l, int64_t val) {
  if (l && l->elem_kind == 1 && l->len < l->cap && !iris_tx_top) {
    ((int64_t *)l->raw_data)[l->len++] = val;
    return;
  }
  list_push_i64_slow(l, val);
}
static IRIS_LIST_SLOW void list_push_f64_slow(IrisList *l, double val) {
  if (!iris_tx_top && l) {
    if (l->len == 0 && l->elem_kind == 0 && !l->chunks) {
      iris_list_start_numbers(l, 2, IRIS_SMALL_LIST_CAP,
                              xmalloc(sizeof(double) * IRIS_SMALL_LIST_CAP));
    }
    if (l->elem_kind == 2) {
      if (l->len == l->cap) {
        l->cap = l->cap < 16 ? 16 : l->cap * 2;
        l->raw_data = xrealloc(l->raw_data, sizeof(double) * l->cap);
      }
      ((double *)l->raw_data)[l->len++] = val;
      return;
    }
  }
  iris_tx_record_list(l);
  iris_list_ensure_boxed(l);
  if (l->len == l->cap) {
    l->cap = l->cap ? l->cap * 2 : 8;
    l->data = xrealloc(l->data, sizeof(IrisVal *) * l->cap);
  }
  IrisVal *r = iris_list_arena_slot(l);
  r->tag = IRIS_TAG_F64;
  r->f64 = val;
  l->data[l->len++] = r;
}
void iris_list_push_f64(IrisList *l, double val) {
  if (l && l->elem_kind == 2 && l->len < l->cap && !iris_tx_top) {
    ((double *)l->raw_data)[l->len++] = val;
    return;
  }
  list_push_f64_slow(l, val);
}
/* A `list<u8>` takes one byte for each element. */
static IRIS_LIST_SLOW void list_push_u8_slow(IrisList *l, uint8_t val) {
  if (!iris_tx_top && l) {
    if (l->len == 0 && l->elem_kind == 0 && !l->chunks)
      iris_list_start_numbers(l, 3, 32, xmalloc(32));
    if (l->elem_kind == 3) {
      if (l->len == l->cap) {
        l->cap *= 2;
        list_resize_numbers(l, l->cap, l->len);
      }
      ((uint8_t *)l->raw_data)[l->len++] = val;
      return;
    }
  }
  list_push_i64_slow(l, val);
}
void iris_list_push_u8(IrisList *l, uint8_t val) {
  if (l && l->elem_kind == 3 && l->len < l->cap && !iris_tx_top) {
    ((uint8_t *)l->raw_data)[l->len++] = val;
    return;
  }
  list_push_u8_slow(l, val);
}
#undef IRIS_LIST_SLOW
static size_t list_number_size(int kind) { return kind == 3 ? 1 : 8; }
void *iris_list_reserve_push_fast(IrisList *l, int64_t count,
                                  int32_t elem_kind) {
  if (!l || count <= 0 || iris_tx_top || elem_kind < 1 || elem_kind > 3)
    return NULL;
  if (l->elem_kind != elem_kind && (l->len || l->elem_kind || l->chunks))
    return NULL;

  // Check the final length before narrowing count, doubling capacity or
  // exposing a pointer to the compiler's bulk store loop.
  const size_t limit = (PTRDIFF_MAX - sizeof(IrisAllocHeader)) / 8;
  if (l->len > limit || (uint64_t)count > limit - l->len) {
    iris_runtime_error("E0409", "integer overflow in list capacity");
    iris_fatal();
  }
  size_t old_len = l->len;
  size_t need = old_len + (size_t)count;
  size_t size = list_number_size(elem_kind);
  if (!l->elem_kind) {
    iris_list_start_numbers(l, (uint8_t)elem_kind, need, xmalloc(need * size));
  } else if (need > l->cap) {
    size_t cap = l->cap ? l->cap : 16;
    while (cap < need)
      cap = cap > limit / 2 ? need : cap * 2;
    list_resize_numbers(l, cap * size, old_len * size);
    l->cap = cap;
  }
  l->len = need;
  return (char *)l->raw_data + old_len * size;
}

void iris_list_push_repeat_i64(IrisList *l, int64_t count, int64_t val) {
  if (!l || count <= 0)
    return;
  int64_t *dst = iris_list_reserve_push_fast(l, count, 1);
  if (dst) {
    for (int64_t k = 0; k < count; k++)
      dst[k] = val;
    return;
  }
  for (int64_t k = 0; k < count; k++)
    iris_list_push_i64(l, val);
}

void iris_list_push_repeat_f64(IrisList *l, int64_t count, double val) {
  if (!l || count <= 0)
    return;
  double *dst = iris_list_reserve_push_fast(l, count, 2);
  if (dst) {
    for (int64_t k = 0; k < count; k++)
      dst[k] = val;
    return;
  }
  for (int64_t k = 0; k < count; k++)
    iris_list_push_f64(l, val);
}
int64_t iris_list_len(IrisList *l) { return l ? (int64_t)l->len : 0; }
IrisVal *iris_list_get(IrisList *l, int64_t idx) {
  if (!l || idx < 0 || (size_t)idx >= l->len) {
    iris_runtime_error("E0403",
                       "index %" PRId64 " is out of bounds for length %zu",
                       (int64_t)idx, l ? l->len : (size_t)0);
    iris_fatal();
  }
  iris_list_ensure_boxed(l);
  return l->data[idx];
}
int64_t iris_list_get_i64(IrisList *l, int64_t idx) {
  if (l && idx >= 0 && (size_t)idx < l->len) {
    int kind = IRIS_READ_FLAG(&l->elem_kind);
    if (kind == 1)
      return ((const int64_t *)l->raw_data)[idx];
    if (kind == 3)
      return ((const uint8_t *)l->raw_data)[idx];
    if (kind == 0) {
      IrisVal *v = l->data[idx];
      if (v && v->tag == IRIS_TAG_I64)
        return v->i64;
    }
  }
  return iris_unbox_i64(iris_list_get(l, idx));
}
uint8_t iris_list_get_u8(IrisList *l, int64_t idx) {
  return (uint8_t)iris_list_get_i64(l, idx);
}
double iris_list_get_f64(IrisList *l, int64_t idx) {
  if (l && idx >= 0 && (size_t)idx < l->len) {
    int kind = IRIS_READ_FLAG(&l->elem_kind);
    if (kind == 2)
      return ((const double *)l->raw_data)[idx];
    if (kind == 0) {
      IrisVal *v = l->data[idx];
      if (v && v->tag == IRIS_TAG_F64)
        return v->f64;
    }
  }
  return iris_unbox_f64(iris_list_get(l, idx));
}
void iris_list_set(IrisList *l, int64_t idx, IrisVal *val) {
  iris_tx_record_list(l);
  iris_list_ensure_boxed(l);
  /* A choice value without a payload travels as an immediate tag, not a
   * pointer: it has no `tag` to read (#200). Such values are stored as they
   * are, as `iris_list_push` does. */
  if (!iris_tx_top && l && idx >= 0 && (size_t)idx < l->len && val &&
      !iris_is_immediate_tag(val) && l->data[idx] &&
      !iris_is_immediate_tag(l->data[idx])) {
    IrisVal *old = l->data[idx];
    if (old->tag == val->tag) {
      if (val->tag == IRIS_TAG_I64 || val->tag == IRIS_TAG_F64 ||
          val->tag == IRIS_TAG_I32 || val->tag == IRIS_TAG_F32 ||
          val->tag == IRIS_TAG_BOOL) {
        old->i64 = val->i64;
        /* Only a temporary box of its own: a value inside another
         * list's arena is not this function's to free. */
        if (ds_contains(val))
          xfree(val);
        return;
      }
    }
  }
  coll_lock(&l->lock);
  if (idx < 0 || (size_t)idx >= l->len) {
    coll_unlock(&l->lock);
    iris_runtime_error("E0403",
                       "index %" PRId64 " is out of bounds for length %zu",
                       (int64_t)idx, l ? l->len : (size_t)0);
    iris_fatal();
  }
  if (val)
    iris_retain(val);
  IrisVal *before = l->data[idx];
  int owned = before && !iris_list_is_chunk_ptr(l, before);
  l->data[idx] = val;
  coll_unlock(&l->lock);
  if (owned)
    iris_release(before);
}
void iris_list_set_i64(IrisList *l, int64_t idx, int64_t val) {
  if (!iris_tx_top && l && idx >= 0 && (size_t)idx < l->len) {
    if (l->elem_kind == 1) {
      ((int64_t *)l->raw_data)[idx] = val;
      return;
    }
    if (l->elem_kind == 0) {
      IrisVal *v = l->data[idx];
      if (v && v->tag == IRIS_TAG_I64) {
        v->i64 = val;
        return;
      }
    }
  }
  iris_list_set(l, idx, iris_box_i64(val));
}
void iris_list_set_u8(IrisList *l, int64_t idx, uint8_t val) {
  if (!iris_tx_top && l && idx >= 0 && (size_t)idx < l->len &&
      l->elem_kind == 3)
    ((uint8_t *)l->raw_data)[idx] = val;
  else
    iris_list_set_i64(l, idx, val);
}
void iris_list_set_f64(IrisList *l, int64_t idx, double val) {
  if (!iris_tx_top && l && idx >= 0 && (size_t)idx < l->len) {
    if (l->elem_kind == 2) {
      ((double *)l->raw_data)[idx] = val;
      return;
    }
    if (l->elem_kind == 0) {
      IrisVal *v = l->data[idx];
      if (v && v->tag == IRIS_TAG_F64) {
        v->f64 = val;
        return;
      }
    }
  }
  iris_list_set(l, idx, iris_box_f64(val));
}
/* Element `i`, wherever it is: a plain number is written to `spare`. Unlike
 * `iris_list_get` this leaves the list as it is. Boxes for every number take
 * eight times the memory, and make all that follows slower. */
static inline IrisVal *list_at(IrisList *l, size_t i, IrisVal *spare) {
  int kind = IRIS_READ_FLAG(&l->elem_kind);
  if (kind == 0)
    return l->data[i];
  spare->vflags = IRIS_VFLAG_ARENA; /* nobody's object: to be copied */
  spare->tag = kind == 2 ? IRIS_TAG_F64 : IRIS_TAG_I64;
  if (kind == 1)
    spare->i64 = ((const int64_t *)l->raw_data)[i];
  else if (kind == 2)
    spare->f64 = ((const double *)l->raw_data)[i];
  else
    spare->i64 = ((const uint8_t *)l->raw_data)[i];
  return spare;
}

/* A new list of the plain numbers from `start` to `end`, or NULL when the
 * list holds boxes. */
static IrisList *list_copy_numbers(IrisList *l, size_t start, size_t end) {
  int kind = IRIS_READ_FLAG(&l->elem_kind);
  if (kind == 0)
    return NULL;
  IrisList *r = iris_list_new();
  if (start >= end)
    return r;
  size_t size = list_number_size(kind), n = end - start;
  void *numbers = xmalloc(n * size);
  memcpy(numbers, (const char *)l->raw_data + start * size, n * size);
  iris_list_start_numbers(r, (uint8_t)kind, n, numbers);
  r->len = n;
  return r;
}

static IrisVal *number_box(const IrisVal *v);

IrisVal *iris_list_pop(IrisList *l) {
  iris_tx_record_list(l);
  if (l->elem_kind != 0 && l->len > 0) {
    IrisVal spare;
    IrisVal *last = list_at(l, l->len - 1, &spare);
    l->len--;
    return number_box(last);
  }
  iris_list_ensure_boxed(l);
  coll_lock(&l->lock);
  if (l->len == 0) {
    coll_unlock(&l->lock);
    fprintf(stderr, "iris: pop on empty list\n");
    iris_fatal();
  }
  IrisVal *v = l->data[--l->len];
  coll_unlock(&l->lock);
  return v;
}

// ---------------------------------------------------------------------------
// Map (separate-chaining hash map, string keys)
// ---------------------------------------------------------------------------

#define MAP_INIT_BUCKETS 16u

static size_t hash_str(const char *s) {
  uint64_t h = 14695981039346656037ULL;
  while (*s) {
    h ^= (unsigned char)*s++;
    h *= 1099511628211ULL;
  }
  h ^= h >> 30;
  return (size_t)h;
}
static size_t hash_number(int64_t key) {
  uint64_t h = (uint64_t)key;
  h = (h ^ (h >> 30)) * UINT64_C(0xbf58476d1ce4e5b9);
  h = (h ^ (h >> 27)) * UINT64_C(0x94d049bb133111eb);
  return (size_t)(h ^ (h >> 31));
}
/* The number that `text` writes the way `iris_value_to_str` writes one. */
static int number_of_text(const char *text, int64_t *out) {
  int below = *text == '-';
  const char *p = text + below;
  uint64_t most = (uint64_t)INT64_MAX + (uint64_t)below, n = 0;
  if (!*p || (*p == '0' && (p[1] || below)))
    return 0;
  for (; *p; p++) {
    if (*p < '0' || *p > '9')
      return 0;
    uint64_t digit = (uint64_t)(*p - '0');
    if (n > (most - digit) / 10)
      return 0;
    n = n * 10 + digit;
  }
  *out = below ? (int64_t)(0 - n) : (int64_t)n;
  return 1;
}
/* A map with whole numbers as keys finds an entry by the number, without
 * writing its text. A key can still come as text, or be too large for an
 * `int64_t`: this gives such an entry the same place on every way. */
static size_t map_text_hash(const IrisMap *m, const char *key) {
  int64_t number;
  return m->key_order == IRIS_KEYS_INTEGER && number_of_text(key, &number)
             ? hash_number(number)
             : hash_str(key);
}
static int map_number_key(const IrisMap *m, const IrisVal *key, int64_t *out) {
  if (!m || !key || m->key_order != IRIS_KEYS_INTEGER)
    return 0;
  if (key->tag == IRIS_TAG_I64 || (key->tag == IRIS_TAG_U64 && key->i64 >= 0))
    *out = key->i64;
  else if (key->tag == IRIS_TAG_I32)
    *out = key->i32;
  else
    return 0;
  return 1;
}
static IrisMapEntry *map_find_number(const IrisMap *m, int64_t number) {
  size_t hash = hash_number(number);
  IrisMapEntry *e = m->buckets[hash & (m->n_buckets - 1)];
  while (e && !(e->has_number && e->number == number))
    e = e->next;
  return e;
}

/* A map with whole numbers as keys and as values starts as a flat table of
 * pairs: an entry takes 16 bytes instead of about 140, so a large map stays in
 * the processor's caches. The first function that needs entries makes them
 * (`map_entries_of`), and from then on the map is like any other.
 *
 * A pair is where its key belongs, or in the next free place after that. */
struct IrisFlatMap {
  struct IrisFlatMap *older;
  size_t cap;    /* a power of two */
  int64_t shift; /* 64 less its exponent */
  int64_t pairs[]; /* key, value, key, value, .. */
};
#if !defined(_MSC_VER) && INTPTR_MAX == INT64_MAX
/* Generated code looks into the table itself. */
_Static_assert(offsetof(IrisMap, flat) == 32, "IrisMap.flat offset mismatch");
_Static_assert(offsetof(struct IrisFlatMap, shift) == 16 &&
                   offsetof(struct IrisFlatMap, pairs) == 24,
               "IrisFlatMap offset mismatch");
#endif
#define FLAT_FREE INT64_MIN /* no key of a flat table */

static inline size_t flat_place(const IrisFlatMap *t, int64_t key) {
  return (size_t)(((uint64_t)key * UINT64_C(0x9E3779B97F4A7C15)) >> t->shift);
}
/* The pair of `key`, or the free one where it would go. */
static inline int64_t *flat_find(IrisFlatMap *t, int64_t key) {
  size_t at = flat_place(t, key);
  for (;;) {
    int64_t *pair = &t->pairs[2 * at];
    if (pair[0] == key || pair[0] == FLAT_FREE)
      return pair;
    at = (at + 1) & (t->cap - 1);
  }
}
static IrisFlatMap *flat_new(size_t cap) {
  IrisFlatMap *t =
      (IrisFlatMap *)xmalloc(sizeof(IrisFlatMap) + cap * 2 * sizeof(int64_t));
  t->cap = cap;
  t->shift = 64;
  for (size_t c = cap; c > 1; c /= 2)
    t->shift--;
  for (size_t i = 0; i < cap; i++)
    t->pairs[2 * i] = FLAT_FREE;
  return t;
}
/* A table that is not used any more. With several threads, one may still be
 * reading it: then it goes with the map. */
static void flat_retire(IrisMap *m, IrisFlatMap *t) {
  if (!iris_mt_active()) {
    xfree(t);
    return;
  }
  t->older = m->was_flat;
  m->was_flat = t;
}
/* 0 when the pair cannot be in a flat table. The caller holds the lock. */
static int flat_set(IrisMap *m, int64_t key, int64_t val) {
  IrisFlatMap *t = m->flat;
  if (key == FLAT_FREE || (!t && m->len > 0))
    return 0;
  if (!t)
    IRIS_SET_PTR(&m->flat, t = flat_new(16));
  int64_t *pair = flat_find(t, key);
  if (pair[0] == FLAT_FREE) {
    if ((m->len + 1) * 3 > t->cap * 2) {
      IrisFlatMap *grown = flat_new(t->cap * 2);
      for (size_t i = 0; i < t->cap; i++) {
        const int64_t *from = &t->pairs[2 * i];
        if (from[0] == FLAT_FREE)
          continue;
        int64_t *to = flat_find(grown, from[0]);
        to[0] = from[0];
        to[1] = from[1];
      }
      IRIS_SET_PTR(&m->flat, grown);
      flat_retire(m, t);
      pair = flat_find(grown, key);
    }
    pair[0] = key;
    m->len++;
  }
  pair[1] = val;
  return 1;
}
/* Takes a pair out and moves those back that had to make way for it. */
static void flat_remove(IrisMap *m, int64_t key) {
  IrisFlatMap *t = m->flat;
  int64_t *pair = key == FLAT_FREE ? NULL : flat_find(t, key);
  if (!pair || pair[0] == FLAT_FREE)
    return;
  size_t mask = t->cap - 1, hole = (size_t)(pair - t->pairs) / 2, at = hole;
  for (;;) {
    at = (at + 1) & mask;
    int64_t *next = &t->pairs[2 * at];
    if (next[0] == FLAT_FREE)
      break;
    size_t home = flat_place(t, next[0]);
    if (((at - home) & mask) >= ((at - hole) & mask)) {
      t->pairs[2 * hole] = next[0];
      t->pairs[2 * hole + 1] = next[1];
      hole = at;
    }
  }
  t->pairs[2 * hole] = FLAT_FREE;
  m->len--;
}

static IrisMapEntry *map_new_entry(const IrisMap *m, const char *key, size_t hash);
static void iris_map_grow(IrisMap *m);

/* From here on the map has entries. The caller holds the lock. */
static void map_entries_locked(IrisMap *m) {
  IrisFlatMap *t = m->flat;
  if (!t)
    return;
  while ((m->len + 1) * 4 >= m->n_buckets * 3)
    iris_map_grow(m);
  for (size_t i = 0; i < t->cap; i++) {
    int64_t key = t->pairs[2 * i];
    if (key == FLAT_FREE)
      continue;
    char text[24];
    snprintf(text, sizeof text, "%" PRId64, key);
    IrisMapEntry *e = map_new_entry(m, text, hash_number(key));
    e->inline_i64 = t->pairs[2 * i + 1];
    e->is_inline_i64 = 1;
    size_t h = e->hash & (m->n_buckets - 1);
    e->next = m->buckets[h];
    m->buckets[h] = e;
  }
  IRIS_SET_PTR(&m->flat, NULL);
  flat_retire(m, t);
}
static inline void map_entries_of(IrisMap *m) {
  if (m && IRIS_READ_PTR(&m->flat)) {
    coll_lock(&m->lock);
    map_entries_locked(m);
    coll_unlock(&m->lock);
  }
}

static void iris_map_box_entry(IrisMapEntry *e) {
  int shared = iris_mt_active();
  if (shared)
    pthread_mutex_lock(&boxing_mu);
  if (e->is_inline_i64) {
    IrisVal *bv = iris_box_i64(e->inline_i64);
    iris_retain(bv);
    e->val = bv;
    IRIS_SET_FLAG(&e->is_inline_i64, 0);
  }
  if (shared)
    pthread_mutex_unlock(&boxing_mu);
}
static inline IrisVal *iris_map_entry_val(IrisMapEntry *e) {
  if (IRIS_READ_FLAG(&e->is_inline_i64))
    iris_map_box_entry(e);
  return e->val;
}

static void iris_map_grow(IrisMap *m) {
  size_t new_n = m->n_buckets ? m->n_buckets * 2 : MAP_INIT_BUCKETS;
  IrisMapEntry **nb = xcalloc(new_n, sizeof(IrisMapEntry *));
  for (size_t i = 0; i < m->n_buckets; i++) {
    IrisMapEntry *e = m->buckets[i];
    while (e) {
      IrisMapEntry *next = e->next;
      size_t idx = e->hash & (new_n - 1);
      e->next = nb[idx];
      nb[idx] = e;
      e = next;
    }
  }
  xfree(m->buckets);
  m->buckets = nb;
  m->n_buckets = new_n;
}

IrisMap *iris_map_new(void) {
  IrisMap *m = xcalloc(1, sizeof(IrisMap));
  m->n_buckets = MAP_INIT_BUCKETS;
  m->buckets = xcalloc(m->n_buckets, sizeof(IrisMapEntry *));
  return m;
}
IrisMap *iris_map_new_by(int32_t key_order) {
  IrisMap *m = iris_map_new();
  m->key_order = (uint8_t)key_order;
  return m;
}
/* Keeps `key` itself with the entry of its text `key_str`, for keys that
 * cannot be read back from their text (records, choices, tuples, lists). */
int64_t iris_map_note_key(IrisMap *m, const char *key_str, IrisVal *key) {
  if (!key)
    return 0;
  /* The box arrives without an owner: held here, it goes with the release
   * below unless an entry took it. */
  iris_retain(key);
  if (m && key_str) {
    map_entries_of(m);
    coll_lock(&m->lock);
    size_t hash = map_text_hash(m, key_str);
    IrisMapEntry *e = m->buckets[hash & (m->n_buckets - 1)];
    while (e && (e->hash != hash || strcmp(e->key, key_str) != 0))
      e = e->next;
    if (e && !e->key_val) {
      iris_retain(key);
      e->key_val = key;
    }
    coll_unlock(&m->lock);
  }
  iris_release(key);
  return 0;
}
/* An entry for `key` that is in no bucket yet and has no value. */
static IrisMapEntry *map_new_entry(const IrisMap *m, const char *key, size_t hash) {
  size_t size = strlen(key) + 1;
  IrisMapEntry *e = xcalloc(1, sizeof(IrisMapEntry) + size);
  e->key = (char *)(e + 1);
  memcpy(e->key, key, size);
  e->hash = hash;
  e->has_number =
      m->key_order == IRIS_KEYS_INTEGER && number_of_text(key, &e->number);
  return e;
}
void iris_map_set_str(IrisMap *m, const char *key_in, IrisVal *val) {
  if (!m || !key_in)
    return;
  map_entries_of(m);
  iris_tx_record_map(m);
  coll_lock(&m->lock);
  size_t hash = map_text_hash(m, key_in);
  size_t h = hash & (m->n_buckets - 1);
  for (IrisMapEntry *e = m->buckets[h]; e; e = e->next) {
    if (e->hash == hash && strcmp(e->key, key_in) == 0) {
      if (val)
        iris_retain(val);
      IrisVal *before = e->val;
      e->is_inline_i64 = 0;
      e->inline_i64 = 0;
      e->val = val;
      coll_unlock(&m->lock);
      if (before)
        iris_release(before);
      return;
    }
  }
  if ((m->len + 1) * 4 >= m->n_buckets * 3) {
    iris_map_grow(m);
    h = hash & (m->n_buckets - 1);
  }
  IrisMapEntry *e = map_new_entry(m, key_in, hash);
  e->inline_i64 = 0;
  e->is_inline_i64 = 0;
  e->key_val = NULL;
  e->val = val;
  if (val)
    iris_retain(val);
  e->next = m->buckets[h];
  m->buckets[h] = e;
  m->len++;
  coll_unlock(&m->lock);
}
void iris_map_set_str_i64(IrisMap *m, const char *key_in, int64_t val) {
  if (!m || !key_in)
    return;
  map_entries_of(m);
  if (!iris_tx_top) {
    coll_lock(&m->lock);
    size_t hash = map_text_hash(m, key_in);
    size_t h = hash & (m->n_buckets - 1);
    for (IrisMapEntry *e = m->buckets[h]; e; e = e->next) {
      if (e->hash == hash && strcmp(e->key, key_in) == 0) {
        if (e->is_inline_i64) {
          e->inline_i64 = val;
          coll_unlock(&m->lock);
          return;
        }
        IrisVal *before = e->val;
        e->val = NULL;
        e->inline_i64 = val;
        e->is_inline_i64 = 1;
        coll_unlock(&m->lock);
        if (before)
          iris_release(before);
        return;
      }
    }
    if ((m->len + 1) * 4 >= m->n_buckets * 3) {
      iris_map_grow(m);
      h = hash & (m->n_buckets - 1);
    }
    IrisMapEntry *e = map_new_entry(m, key_in, hash);
    e->key_val = NULL;
    e->val = NULL;
    e->inline_i64 = val;
    e->is_inline_i64 = 1;
    e->next = m->buckets[h];
    m->buckets[h] = e;
    m->len++;
    coll_unlock(&m->lock);
    return;
  }
  iris_map_set_str(m, key_in, iris_box_i64(val));
}
int iris_map_get_str_i64(IrisMap *m, const char *key_in, int64_t *out_val) {
  if (!m || !key_in || !out_val)
    return 0;
  map_entries_of(m);
  size_t hash = map_text_hash(m, key_in);
  size_t h = hash & (m->n_buckets - 1);
  for (IrisMapEntry *e = m->buckets[h]; e; e = e->next) {
    if (e->hash == hash && strcmp(e->key, key_in) == 0) {
      if (IRIS_READ_FLAG(&e->is_inline_i64)) {
        *out_val = e->inline_i64;
        return 1;
      }
      if (e->val && e->val->tag == IRIS_TAG_I64) {
        *out_val = e->val->i64;
        return 1;
      }
      return 0;
    }
  }
  return 0;
}
/* The entry of `number`, a new one if there is none. The caller holds the lock. */
static IrisMapEntry *map_entry_of_number(IrisMap *m, int64_t number) {
  IrisMapEntry *e = map_find_number(m, number);
  if (e)
    return e;
  char text[24];
  snprintf(text, sizeof text, "%" PRId64, number);
  if ((m->len + 1) * 4 >= m->n_buckets * 3)
    iris_map_grow(m);
  e = map_new_entry(m, text, hash_number(number));
  size_t h = e->hash & (m->n_buckets - 1);
  e->next = m->buckets[h];
  m->buckets[h] = e;
  m->len++;
  return e;
}
void iris_map_set_i64_i64(IrisMap *m, int64_t key, int64_t val) {
  if (!m)
    return;
  if (iris_tx_top || m->key_order != IRIS_KEYS_INTEGER) {
    IrisVal *boxed = iris_box_i64(key);
    iris_retain(boxed);
    iris_map_set(m, boxed, iris_box_i64(val));
    iris_release(boxed);
    return;
  }
  /* A new value for a key that is there moves nothing. */
  IrisFlatMap *t = IRIS_READ_PTR(&m->flat);
  int64_t *pair = t && key != FLAT_FREE ? flat_find(t, key) : NULL;
  if (pair && pair[0] == key) {
    pair[1] = val;
    return;
  }
  coll_lock(&m->lock);
  if (flat_set(m, key, val)) {
    coll_unlock(&m->lock);
    return;
  }
  map_entries_locked(m);
  IrisMapEntry *e = map_entry_of_number(m, key);
  IrisVal *before = e->val;
  e->val = NULL;
  e->inline_i64 = val;
  e->is_inline_i64 = 1;
  coll_unlock(&m->lock);
  if (before)
    iris_release(before);
}
int iris_map_get_i64_i64(IrisMap *m, int64_t key, int64_t *out_val) {
  if (!m || !out_val)
    return 0;
  if (m->key_order != IRIS_KEYS_INTEGER) {
    char text[24];
    snprintf(text, sizeof text, "%" PRId64, key);
    return iris_map_get_str_i64(m, text, out_val);
  }
  IrisFlatMap *t = IRIS_READ_PTR(&m->flat);
  if (t) {
    if (key == FLAT_FREE)
      return 0;
    const int64_t *pair = flat_find(t, key);
    if (pair[0] != key)
      return 0;
    *out_val = pair[1];
    return 1;
  }
  IrisMapEntry *e = map_find_number(m, key);
  if (!e)
    return 0;
  if (IRIS_READ_FLAG(&e->is_inline_i64))
    *out_val = e->inline_i64;
  else if (e->val && e->val->tag == IRIS_TAG_I64)
    *out_val = e->val->i64;
  else
    return 0;
  return 1;
}
void iris_map_set(IrisMap *m, IrisVal *key, IrisVal *val) {
  int64_t number;
  if (map_number_key(m, key, &number)) {
    /* A number as value is kept in the entry itself, but not in a
     * transaction, as in `iris_map_set_str_i64`. */
    int plain = val && val->tag == IRIS_TAG_I64 && !iris_tx_top;
    map_entries_of(m);
    if (val)
      iris_retain(val);
    iris_tx_record_map(m);
    coll_lock(&m->lock);
    IrisMapEntry *e = map_entry_of_number(m, number);
    IrisVal *before = e->val;
    e->val = plain ? NULL : val;
    e->inline_i64 = plain ? val->i64 : 0;
    e->is_inline_i64 = (uint8_t)plain;
    coll_unlock(&m->lock);
    if (before)
      iris_release(before);
    /* A box that nothing else holds goes with this. */
    if (plain)
      iris_release(val);
    return;
  }
  /* Stringify the key BEFORE taking the lock: `iris_value_to_str` walks a
   * list value and would re-enter `iris_list_get`, deadlocking on a
   * non-recursive mutex. */
  char *key_str = iris_value_to_str(key);
  iris_map_set_str(m, key_str, val);
  xfree(key_str);
}
IrisOption *iris_map_get_str(IrisMap *m, const char *key_in) {
  if (!m || !key_in)
    return iris_make_none();
  map_entries_of(m);
  size_t hash = map_text_hash(m, key_in);
  size_t h = hash & (m->n_buckets - 1);
  for (IrisMapEntry *e = m->buckets[h]; e; e = e->next)
    if (e->hash == hash && strcmp(e->key, key_in) == 0)
      return iris_make_some(iris_map_entry_val(e));
  return iris_make_none();
}
IrisOption *iris_map_get(IrisMap *m, IrisVal *key) {
  int64_t number;
  if (map_number_key(m, key, &number)) {
    int64_t found;
    if (IRIS_READ_PTR(&m->flat))
      return iris_map_get_i64_i64(m, number, &found)
                 ? iris_make_some(iris_box_i64(found))
                 : iris_make_none();
    IrisMapEntry *e = map_find_number(m, number);
    if (!e)
      return iris_make_none();
    return iris_make_some(IRIS_READ_FLAG(&e->is_inline_i64)
                              ? iris_box_i64(e->inline_i64)
                              : e->val);
  }
  char *key_str = iris_value_to_str(key);
  IrisOption *opt = iris_map_get_str(m, key_str);
  xfree(key_str);
  return opt;
}
int iris_map_contains_str(IrisMap *m, const char *key_in) {
  if (!m || !key_in)
    return 0;
  map_entries_of(m);
  size_t hash = map_text_hash(m, key_in);
  size_t h = hash & (m->n_buckets - 1);
  for (IrisMapEntry *e = m->buckets[h]; e; e = e->next)
    if (e->hash == hash && strcmp(e->key, key_in) == 0)
      return 1;
  return 0;
}
int iris_map_contains(IrisMap *m, IrisVal *key) {
  int64_t number;
  if (map_number_key(m, key, &number)) {
    int64_t found;
    return IRIS_READ_PTR(&m->flat) ? iris_map_get_i64_i64(m, number, &found)
                                   : map_find_number(m, number) != NULL;
  }
  char *key_str = iris_value_to_str(key);
  int found = iris_map_contains_str(m, key_str);
  xfree(key_str);
  return found;
}
void iris_map_remove_str(IrisMap *m, const char *key_in) {
  if (!m || !key_in)
    return;
  map_entries_of(m);
  iris_tx_record_map(m);
  coll_lock(&m->lock);
  size_t hash = map_text_hash(m, key_in);
  size_t h = hash & (m->n_buckets - 1);
  IrisMapEntry **pp = &m->buckets[h];
  while (*pp) {
    if ((*pp)->hash == hash && strcmp((*pp)->key, key_in) == 0) {
      IrisMapEntry *doomed = *pp;
      *pp = doomed->next;
      m->len--;
      coll_unlock(&m->lock);
      if (doomed->val)
        iris_release(doomed->val);
      if (doomed->key_val)
        iris_release(doomed->key_val);
      if (doomed->key && doomed->key != (char *)(doomed + 1))
        xfree(doomed->key);
      xfree(doomed);
      return;
    }
    pp = &(*pp)->next;
  }
  coll_unlock(&m->lock);
}
void iris_map_remove(IrisMap *m, IrisVal *key) {
  int64_t number;
  if (!iris_tx_top && map_number_key(m, key, &number) &&
      IRIS_READ_PTR(&m->flat)) {
    coll_lock(&m->lock);
    if (m->flat) {
      flat_remove(m, number);
      coll_unlock(&m->lock);
      return;
    }
    coll_unlock(&m->lock);
  }
  char *key_str = iris_value_to_str(key); /* see iris_map_set */
  iris_map_remove_str(m, key_str);
  xfree(key_str);
}
int64_t iris_map_len(IrisMap *m) { return (int64_t)m->len; }

// ---------------------------------------------------------------------------
// Extended list operations
// ---------------------------------------------------------------------------

static int iris_val_equal(IrisVal *a, IrisVal *b);
int iris_enum_eq(IrisVal *a, IrisVal *b);

int iris_list_eq(IrisList *a, IrisList *b) {
  if (a == b)
    return 1;
  if (!a || !b)
    return 0;
  if (a->len != b->len)
    return 0;
  int kind = IRIS_READ_FLAG(&a->elem_kind);
  if ((kind == 1 || kind == 3) && IRIS_READ_FLAG(&b->elem_kind) == kind)
    return memcmp(a->raw_data, b->raw_data, a->len * list_number_size(kind)) ==
           0;
  IrisVal x, y;
  for (size_t i = 0; i < a->len; i++) {
    if (!iris_val_equal(list_at(a, i, &x), list_at(b, i, &y)))
      return 0;
  }
  return 1;
}

int iris_option_eq(IrisOption *a, IrisOption *b) {
  if (a == b)
    return 1;
  if (!a || !b)
    return 0;
  if (!a->has_value && !b->has_value)
    return 1;
  if (a->has_value != b->has_value)
    return 0;
  return iris_val_equal(a->value, b->value);
}

/* `ok(1) == ok(1)`: same side and equal values (#201). Native code compared
 * two results by address before, so equal results were unequal. */
int iris_result_eq(IrisResult *a, IrisResult *b) {
  if (a == b)
    return 1;
  if (!a || !b)
    return 0;
  if (a->is_ok != b->is_ok)
    return 0;
  return iris_val_equal(a->value, b->value);
}

int iris_map_eq(IrisMap *a, IrisMap *b) {
  if (a == b)
    return 1;
  if (!a || !b)
    return 0;
  if (a->len != b->len)
    return 0;
  map_entries_of(a);
  map_entries_of(b);
  for (size_t i = 0; i < a->n_buckets; i++) {
    IrisMapEntry *cur = a->buckets[i];
    while (cur) {
      /* The key is the stored text. It used to be passed where a boxed value
       * belongs, so no key was ever found and equal maps were unequal. */
      IrisMapEntry *e = b->buckets[cur->hash & (b->n_buckets - 1)];
      while (e && !(e->hash == cur->hash && strcmp(e->key, cur->key) == 0))
        e = e->next;
      if (!e || !iris_val_equal(iris_map_entry_val(cur), iris_map_entry_val(e)))
        return 0;
      cur = cur->next;
    }
  }
  return 1;
}

/* Extract (tag, IrisEnum*) from any of IRIS's hybrid enum representations:
 * immediate pointer-encoded tag (<= 0xFFFF), boxed i64/i32 from containers,
 * or heap-allocated IRIS_TAG_ENUM carrying payload fields. */
static int iris_unpack_enum(IrisVal *v, int64_t *tag_out, IrisEnum **enum_out) {
  if (iris_is_immediate_tag(v)) {
    *tag_out = (int64_t)(uintptr_t)v;
    *enum_out = NULL;
    return 1;
  }
  if (v->tag == IRIS_TAG_ENUM) {
    IrisEnum *e = (IrisEnum *)v->ptr;
    *tag_out = e ? e->tag : 0;
    *enum_out = e;
    return 1;
  }
  if (v->tag == IRIS_TAG_I64) {
    *tag_out = v->i64;
    *enum_out = NULL;
    return 1;
  }
  if (v->tag == IRIS_TAG_I32) {
    *tag_out = (int64_t)v->i32;
    *enum_out = NULL;
    return 1;
  }
  return 0;
}

/* An enum value read out of a container (an option, result, list, map,
 * tuple or another variant's payload). Containers hold a tag-only variant as
 * a boxed i64 they own, so the pointer to that box dangled once the container
 * was released, and `when` or `==` then read freed memory: `unwrap(some(
 * Cause.Battery))` came back as variant 0 (#178). A tag-only variant becomes
 * its immediate tag here, which needs no owner. A payload variant is a heap
 * object the caller retains, and is returned unchanged. */
IrisVal *iris_enum_from_box(IrisVal *v) {
  if (!v || iris_is_immediate_tag(v))
    return v;
  if (v->tag == IRIS_TAG_I64)
    return (IrisVal *)(uintptr_t)v->i64;
  if (v->tag == IRIS_TAG_I32)
    return (IrisVal *)(uintptr_t)(int64_t)v->i32;
  return v;
}

int iris_enum_eq(IrisVal *a, IrisVal *b) {
  if (a == b)
    return 1;
  int64_t tag_a = 0, tag_b = 0;
  IrisEnum *enum_a = NULL;
  IrisEnum *enum_b = NULL;
  if (!iris_unpack_enum(a, &tag_a, &enum_a) ||
      !iris_unpack_enum(b, &tag_b, &enum_b)) {
    return 0;
  }
  if (tag_a != tag_b)
    return 0;
  size_t len_a = enum_a ? enum_a->len : 0;
  size_t len_b = enum_b ? enum_b->len : 0;
  if (len_a != len_b)
    return 0;
  for (size_t i = 0; i < len_a; i++) {
    if (!iris_val_equal(enum_a->fields[i], enum_b->fields[i]))
      return 0;
  }
  return 1;
}

static int iris_val_equal(IrisVal *a, IrisVal *b) {
  if (a == b)
    return 1;
  if (iris_is_immediate_tag(a) || iris_is_immediate_tag(b)) {
    return iris_enum_eq(a, b);
  }
  if (a->tag != b->tag) {
    if ((a->tag == IRIS_TAG_ENUM &&
         (b->tag == IRIS_TAG_I64 || b->tag == IRIS_TAG_I32)) ||
        (b->tag == IRIS_TAG_ENUM &&
         (a->tag == IRIS_TAG_I64 || a->tag == IRIS_TAG_I32))) {
      return iris_enum_eq(a, b);
    }
    return 0;
  }
  switch (a->tag) {
  case IRIS_TAG_I64:
  case IRIS_TAG_U64:
    return a->i64 == b->i64;
  case IRIS_TAG_I32:
    return a->i32 == b->i32;
  case IRIS_TAG_F64:
    return a->f64 == b->f64;
  case IRIS_TAG_F32:
    return a->f32 == b->f32;
  case IRIS_TAG_BOOL:
    return a->boolean == b->boolean;
  case IRIS_TAG_STR:
    return (a->str && b->str && strcmp(a->str, b->str) == 0);
  case IRIS_TAG_LIST:
    return iris_list_eq((IrisList *)a->ptr, (IrisList *)b->ptr);
  case IRIS_TAG_MAP:
    return iris_map_eq((IrisMap *)a->ptr, (IrisMap *)b->ptr);
  case IRIS_TAG_OPTION:
    return iris_option_eq((IrisOption *)a->ptr, (IrisOption *)b->ptr);
  case IRIS_TAG_RESULT:
    return iris_result_eq((IrisResult *)a->ptr, (IrisResult *)b->ptr);
  case IRIS_TAG_TUPLE:
    return iris_list_eq((IrisList *)a->ptr, (IrisList *)b->ptr);
  case IRIS_TAG_ENUM:
    return iris_enum_eq(a, b);
  default:
    return a->ptr == b->ptr;
  }
}

int iris_list_contains(IrisList *l, IrisVal *val) {
  if (!l || !val)
    return 0;
  IrisVal spare;
  for (size_t i = 0; i < l->len; i++) {
    if (iris_val_equal(list_at(l, i, &spare), val))
      return 1;
  }
  return 0;
}

/* NaN goes after every number. */
static int compare_f64(double a, double b) {
  if (a > b || a < b)
    return a > b ? 1 : -1;
  return (a != a) - (b != b);
}

static int iris_val_compare(IrisVal *a, IrisVal *b) {
  if (!a && !b)
    return 0;
  if (!a)
    return -1;
  if (!b)
    return 1;
  if (a->tag != b->tag)
    return (int)a->tag - (int)b->tag;
  switch (a->tag) {
  case IRIS_TAG_I64:
  case IRIS_TAG_U64: /* both above INT64_MAX: ordered as their bits are */
    return (a->i64 > b->i64) ? 1 : (a->i64 < b->i64 ? -1 : 0);
  case IRIS_TAG_I32:
    return (a->i32 > b->i32) ? 1 : (a->i32 < b->i32 ? -1 : 0);
  case IRIS_TAG_F64:
    return compare_f64(a->f64, b->f64);
  case IRIS_TAG_F32:
    return compare_f64(a->f32, b->f32);
  case IRIS_TAG_BOOL:
    return (int)a->boolean - (int)b->boolean;
  case IRIS_TAG_STR:
    if (!a->str && !b->str)
      return 0;
    if (!a->str)
      return -1;
    if (!b->str)
      return 1;
    return strcmp(a->str, b->str);
  default:
    return 0;
  }
}

/* ---- stable merge sort (O(n log n), preserves equal-element order) ---- */
static void iris_merge(IrisVal **arr, IrisVal **tmp, size_t lo, size_t mid,
                       size_t hi) {
  size_t i = lo, j = mid, k = lo;
  while (i < mid && j < hi) {
    if (iris_val_compare(arr[i], arr[j]) <= 0)
      tmp[k++] = arr[i++];
    else
      tmp[k++] = arr[j++];
  }
  while (i < mid)
    tmp[k++] = arr[i++];
  while (j < hi)
    tmp[k++] = arr[j++];
  for (size_t x = lo; x < hi; x++)
    arr[x] = tmp[x];
}

static void iris_merge_sort_rec(IrisVal **arr, IrisVal **tmp, size_t lo,
                                size_t hi) {
  if (hi - lo <= 1)
    return;
  size_t mid = lo + (hi - lo) / 2;
  iris_merge_sort_rec(arr, tmp, lo, mid);
  iris_merge_sort_rec(arr, tmp, mid, hi);
  iris_merge(arr, tmp, lo, mid, hi);
}

/* The same for plain numbers: 0.0 and -0.0 keep their order too, and NaN is
 * the only number that is not equal to itself. */
#define SORT_NUMBERS(name, type)                                               \
  static void name(type *a, type *tmp, size_t n) {                             \
    if (n <= 1)                                                                \
      return;                                                                  \
    size_t mid = n / 2, i = 0, j = mid, k = 0;                                 \
    name(a, tmp, mid);                                                         \
    name(a + mid, tmp, n - mid);                                               \
    while (i < mid && j < n) {                                                 \
      int later = a[i] > a[j] || (a[i] != a[i] && a[j] == a[j]);               \
      tmp[k++] = later ? a[j] : a[i];                                          \
      j += (size_t)later;                                                      \
      i += (size_t)!later;                                                     \
    }                                                                          \
    memcpy(tmp + k, a + i, (mid - i) * sizeof(type));                          \
    memcpy(a, tmp, (k + mid - i) * sizeof(type));                              \
  }
SORT_NUMBERS(sort_i64, int64_t)
SORT_NUMBERS(sort_f64, double)
#undef SORT_NUMBERS

static int list_sort_numbers(IrisList *l) {
  if (l->elem_kind == 3) {
    size_t count[256] = {0}, at = 0;
    uint8_t *all = (uint8_t *)l->raw_data;
    for (size_t i = 0; i < l->len; i++)
      count[all[i]]++;
    for (int value = 0; value < 256; value++) {
      memset(all + at, value, count[value]);
      at += count[value];
    }
    return 1;
  }
  void *tmp = l->elem_kind ? malloc(l->len * 8) : NULL;
  if (!tmp)
    return 0;
  if (l->elem_kind == 1)
    sort_i64((int64_t *)l->raw_data, (int64_t *)tmp, l->len);
  else
    sort_f64((double *)l->raw_data, (double *)tmp, l->len);
  free(tmp);
  return 1;
}

void iris_list_sort(IrisList *l) {
  if (!l || l->len <= 1)
    return;
  iris_tx_record_list(l);
  if (list_sort_numbers(l))
    return;
  iris_list_ensure_boxed(l);
  IrisVal **tmp = (IrisVal **)malloc(l->len * sizeof(IrisVal *));
  if (!tmp)
    return; /* OOM — leave list unsorted rather than crash */
  iris_merge_sort_rec(l->data, tmp, 0, l->len);
  free(tmp);
}

IrisList *iris_list_concat(IrisList *a, IrisList *b) {
  if (!a || !b || a->len == 0 || b->len == 0) {
    IrisList *only = a && a->len ? a : b;
    IrisList *copy = only ? list_copy_numbers(only, 0, only->len) : NULL;
    if (copy)
      return copy;
  } else {
    int kind = IRIS_READ_FLAG(&a->elem_kind);
    if (kind && IRIS_READ_FLAG(&b->elem_kind) == kind) {
      size_t size = list_number_size(kind), n = a->len + b->len;
      char *numbers = (char *)xmalloc(n * size);
      memcpy(numbers, a->raw_data, a->len * size);
      memcpy(numbers + a->len * size, b->raw_data, b->len * size);
      IrisList *r = iris_list_new();
      iris_list_start_numbers(r, (uint8_t)kind, n, numbers);
      r->len = n;
      return r;
    }
  }
  IrisList *r = iris_list_new();
  IrisVal spare;
  for (size_t i = 0; a && i < a->len; i++)
    iris_list_push(r, list_at(a, i, &spare));
  for (size_t i = 0; b && i < b->len; i++)
    iris_list_push(r, list_at(b, i, &spare));
  return r;
}

IrisList *iris_list_slice(IrisList *l, int64_t start, int64_t end_idx) {
  if (!l)
    return iris_list_new();
  size_t len = l->len;
  if (start < 0)
    start = 0;
  if ((size_t)end_idx > len)
    end_idx = (int64_t)len;
  if (start >= end_idx)
    return iris_list_new();
  IrisList *r = list_copy_numbers(l, (size_t)start, (size_t)end_idx);
  if (r)
    return r;
  r = iris_list_new();
  for (int64_t i = start; i < end_idx; i++)
    iris_list_push(r, l->data[(size_t)i]);
  return r;
}

/* An array of strings, records or other heap values (a runtime list) put in
 * a generic slot: a copy, so a later store to the original array is not
 * seen through the slot, as in the interpreter. The raw list pointer used to
 * go in where a box was expected. */
IrisVal *iris_box_array_list(IrisList *l) {
  return iris_box_list(iris_list_slice(l, 0, l ? (int64_t)l->len : 0));
}

// ---------------------------------------------------------------------------
// Extended map operations
// ---------------------------------------------------------------------------

/* A map's entries in key order, as the interpreter's sorted map iterates
 * them: listing order must not depend on hashing. Number keys come in the
 * order of the numbers, others in the order of their text (bytewise). The
 * caller frees the returned array (not the entries). */
static int map_entry_cmp(const void *a, const void *b) {
  const IrisMapEntry *x = *(IrisMapEntry *const *)a;
  const IrisMapEntry *y = *(IrisMapEntry *const *)b;
  return strcmp(x->key, y->key);
}
/* Whole numbers as text: `-12` before `-3` before `4` before `10`. */
static int map_integer_cmp(const void *a, const void *b) {
  const char *x = (*(IrisMapEntry *const *)a)->key;
  const char *y = (*(IrisMapEntry *const *)b)->key;
  int below_x = *x == '-', below_y = *y == '-';
  if (below_x != below_y)
    return below_x ? -1 : 1;
  size_t nx = strlen(x), ny = strlen(y);
  int c = nx != ny ? (nx < ny ? -1 : 1) : strcmp(x, y);
  return below_x ? -c : c;
}
static int map_float_cmp(const void *a, const void *b) {
  double x = strtod((*(IrisMapEntry *const *)a)->key, NULL);
  double y = strtod((*(IrisMapEntry *const *)b)->key, NULL);
  if (x < y)
    return -1;
  if (x > y)
    return 1;
  /* What is not a number comes last. */
  if ((x != x) != (y != y))
    return x != x ? 1 : -1;
  return map_entry_cmp(a, b);
}
static IrisMapEntry **map_sorted_entries(IrisMap *m, size_t *count) {
  size_t n = 0;
  map_entries_of(m);
  for (size_t b = 0; b < m->n_buckets; b++)
    for (IrisMapEntry *e = m->buckets[b]; e; e = e->next)
      n++;
  IrisMapEntry **entries =
      (IrisMapEntry **)malloc(sizeof(IrisMapEntry *) * (n ? n : 1));
  size_t i = 0;
  for (size_t b = 0; b < m->n_buckets; b++)
    for (IrisMapEntry *e = m->buckets[b]; e; e = e->next)
      entries[i++] = e;
  qsort(entries, n, sizeof(IrisMapEntry *),
        m->key_order == IRIS_KEYS_INTEGER ? map_integer_cmp
        : m->key_order == IRIS_KEYS_FLOAT ? map_float_cmp
                                          : map_entry_cmp);
  *count = n;
  return entries;
}

IrisList *iris_map_keys(IrisMap *m) {
  IrisList *r = iris_list_new();
  if (!m)
    return r;
  size_t n;
  IrisMapEntry **entries = map_sorted_entries(m, &n);
  for (size_t i = 0; i < n; i++)
    iris_list_push(r, iris_box_str(entries[i]->key));
  free(entries);
  return r;
}

/* The keys as `iris_map_note_key` kept them, in the order of the entries. */
IrisList *iris_map_key_values(IrisMap *m) {
  IrisList *r = iris_list_new();
  if (!m)
    return r;
  size_t n;
  IrisMapEntry **entries = map_sorted_entries(m, &n);
  for (size_t i = 0; i < n; i++)
    if (entries[i]->key_val)
      iris_list_push(r, entries[i]->key_val);
  free(entries);
  return r;
}

IrisList *iris_map_values(IrisMap *m) {
  IrisList *r = iris_list_new();
  if (!m)
    return r;
  size_t n;
  IrisMapEntry **entries = map_sorted_entries(m, &n);
  for (size_t i = 0; i < n; i++)
    iris_list_push(r, iris_map_entry_val(entries[i]));
  free(entries);
  return r;
}

// ---------------------------------------------------------------------------
// File I/O
// ---------------------------------------------------------------------------

/* Every byte of the file at `path`, as a list of i64 (0..255); an empty list
   if it cannot be read. Unlike file_read_all, NUL bytes survive. */
IrisList *iris_file_read_bytes(const char *path) {
  iris_sandbox_require_fs_read(path);
  IrisList *l = iris_list_new();
  FILE *f = path ? fopen(path, "rb") : NULL;
  if (!f)
    return l;
  unsigned char buf[16384];
  size_t n;
  while ((n = fread(buf, 1, sizeof buf, f)) > 0) {
    for (size_t i = 0; i < n; i++)
      iris_list_push_i64(l, (int64_t)buf[i]);
  }
  fclose(f);
  return l;
}

static IrisList *list_of_bytes(void *storage, size_t len, size_t cap) {
  IrisList *l = iris_list_new();
  iris_list_start_numbers(l, 3, cap, storage);
  l->len = len;
  return l;
}

#if !defined(__wasm__)
static int64_t iris_hw_threads(void);
static void par_run(void *(*work)(void *), void *args, size_t arg_size,
                    int64_t shares);

#define READ_SHARE ((size_t)4 << 20) /* what is worth a thread */
#define READ_ONCE ((size_t)1 << 20)

typedef struct {
#ifdef _WIN32
  HANDLE file;
#else
  int file;
#endif
  unsigned char *into;
  uint64_t at;
  size_t size;
  int whole;
} ReadShare;

static void *read_share(void *place) {
  ReadShare *r = (ReadShare *)place;
  size_t have = 0;
#ifdef _WIN32
  /* A handle of its own: the reads of one handle wait for each other. */
  HANDLE own = ReOpenFile(r->file, GENERIC_READ,
                          FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                          FILE_FLAG_SEQUENTIAL_SCAN);
  if (own == INVALID_HANDLE_VALUE)
    return NULL;
  while (have < r->size) {
    size_t left = r->size - have;
    OVERLAPPED from = {0};
    from.Offset = (DWORD)(r->at + have);
    from.OffsetHigh = (DWORD)((r->at + have) >> 32);
    DWORD n = 0;
    if (!ReadFile(own, r->into + have,
                  (DWORD)(left < READ_ONCE ? left : READ_ONCE), &n, &from) ||
        n == 0)
      break;
    have += n;
  }
  CloseHandle(own);
#else
  while (have < r->size) {
    size_t left = r->size - have;
    ssize_t n = pread(r->file, r->into + have,
                      left < READ_ONCE ? left : READ_ONCE,
                      (off_t)(r->at + have));
    if (n < 0 && errno == EINTR)
      continue;
    if (n <= 0)
      break;
    have += (size_t)n;
  }
#endif
  r->whole = have == r->size;
  return NULL;
}

#ifdef _WIN32
/* The bytes of a large file on a disk of this computer, taken as they are asked
 * for: nobody can shorten a file on Windows while it is mapped, and what the
 * program writes stays with it. NULL when there is no such file. */
static void *input_mapped(size_t size) {
  HANDLE file = (HANDLE)_get_osfhandle(_fileno(stdin));
  wchar_t path[512];
  DWORD n = GetFinalPathNameByHandleW(file, path, 512, VOLUME_NAME_DOS);
  /* \\?\C:\... */
  if (size < 2 * READ_SHARE || n < 8 || n >= 512 || path[5] != L':')
    return NULL;
  path[7] = L'\0';
  if (GetDriveTypeW(path) != DRIVE_FIXED)
    return NULL;
  HANDLE whole = CreateFileMappingW(file, NULL, PAGE_WRITECOPY,
                                    (DWORD)((uint64_t)size >> 32), (DWORD)size,
                                    NULL);
  if (!whole)
    return NULL;
  void *view = MapViewOfFile(whole, FILE_MAP_COPY, 0, 0, size);
  CloseHandle(whole);
  return view;
}
#endif

/* A large file on standard input, read by several threads: the first `size`
 * bytes from where it stands, or none of them. */
static size_t input_shares(unsigned char *all, size_t size, int64_t at) {
  int64_t shares = iris_hw_threads();
  if (shares > (int64_t)(size / READ_SHARE))
    shares = (int64_t)(size / READ_SHARE);
  if (shares < 2)
    return 0;
  ReadShare *parts = (ReadShare *)xmalloc(sizeof *parts * (size_t)shares);
  size_t each = (size / (size_t)shares + 65535) & ~(size_t)65535;
  for (int64_t i = 0; i < shares; i++) {
    size_t from = each * (size_t)i < size ? each * (size_t)i : size;
#ifdef _WIN32
    parts[i].file = (HANDLE)_get_osfhandle(_fileno(stdin));
#else
    parts[i].file = fileno(stdin);
#endif
    parts[i].into = all + from;
    parts[i].at = (uint64_t)at + from;
    parts[i].size = size - from < each ? size - from : each;
    parts[i].whole = 0;
  }
  par_run(read_share, parts, sizeof *parts, shares);
  int whole = 1;
  for (int64_t i = 0; i < shares; i++)
    whole &= parts[i].whole;
  xfree(parts);
  return whole ? size : 0;
}
#endif

IrisList *iris_input_bytes(void) {
  size_t cap = 65536, len = 0, n;
  int64_t at = 0; /* how far the program has read it */
  stdin_as_it_is();
  /* A file tells its size: room for all of it and the look past its end. */
#ifdef _WIN32
  struct _stat64 about;
  if (_fstat64(_fileno(stdin), &about) == 0 && about.st_size > 0 &&
      (about.st_mode & _S_IFREG)) {
    at = _ftelli64(stdin);
    cap = (size_t)about.st_size + 1;
  }
  if (at == 0 && cap > 65536) {
    void *view = input_mapped(cap - 1);
    if (view && _fseeki64(stdin, (int64_t)cap - 1, SEEK_SET) == 0) {
      IrisList *l = list_of_bytes(view, cap - 1, cap - 1);
      l->mapped = 1;
      return l;
    }
    if (view)
      UnmapViewOfFile(view);
  }
  int before = _setmode(_fileno(stdin), _O_BINARY);
#elif !defined(__wasm__)
  struct stat about;
  if (fstat(fileno(stdin), &about) == 0 && about.st_size > 0 &&
      S_ISREG(about.st_mode)) {
    at = (int64_t)ftello(stdin);
    cap = (size_t)about.st_size + 1;
  }
#endif
  unsigned char *all = (unsigned char *)xmalloc(cap);
#if !defined(__wasm__)
  if (at >= 0 && (uint64_t)at < cap - 1) {
    len = input_shares(all, cap - 1 - (size_t)at, at);
#ifdef _WIN32
    int moved = !len || _fseeki64(stdin, at + (int64_t)len, SEEK_SET) == 0;
#else
    int moved = !len || fseeko(stdin, (off_t)(at + (int64_t)len), SEEK_SET) == 0;
#endif
    if (!moved)
      len = 0;
  }
#endif
  while ((n = fread(all + len, 1, cap - len, stdin)) > 0) {
    len += n;
    if (len == cap) {
      cap *= 2;
      all = (unsigned char *)xrealloc(all, cap);
    }
  }
#ifdef _WIN32
  if (before != -1)
    _setmode(_fileno(stdin), before);
#endif
  return list_of_bytes(all, len, cap);
}

int64_t iris_output_bytes(IrisList *bytes) {
  size_t len = bytes ? bytes->len : 0;
  if (!len)
    return 1;
  unsigned char *copy = NULL;
  const unsigned char *from = (const unsigned char *)bytes->raw_data;
  if (IRIS_READ_FLAG(&bytes->elem_kind) != 3) {
    from = copy = (unsigned char *)xmalloc(len);
    for (size_t i = 0; i < len; i++)
      copy[i] = (unsigned char)iris_list_get_i64(bytes, (int64_t)i);
  }
  fflush(stdout);
#ifdef _WIN32
  int before = _setmode(_fileno(stdout), _O_BINARY);
#endif
  int done = fwrite(from, 1, len, stdout) == len && fflush(stdout) == 0;
#ifdef _WIN32
  if (before != -1)
    _setmode(_fileno(stdout), before);
#endif
  xfree(copy);
  return done;
}

IrisList *iris_text_bytes(const char *text) {
  size_t len = text ? strlen(text) : 0;
  unsigned char *all = (unsigned char *)xmalloc(len ? len : 1);
  if (len)
    memcpy(all, text, len);
  return list_of_bytes(all, len, len ? len : 1);
}

/* Whether the bytes are UTF-8 without a zero. */
static int bytes_are_text(const unsigned char *b, size_t len) {
  for (size_t i = 0; i < len;) {
    /* Sixteen letters of ASCII at once, as long as there are. */
    for (; i + 16 <= len; i += 16) {
      unsigned char bad = 0;
      for (size_t k = 0; k < 16; k++)
        bad |= (unsigned char)((b[i + k] >> 7) | (b[i + k] == 0));
      if (bad)
        break;
    }
    if (i == len)
      break;
    unsigned char c = b[i];
    if (c && c < 0x80) {
      i++;
      continue;
    }
    size_t more = c >= 0xC2 && c <= 0xDF   ? 1
                  : c >= 0xE0 && c <= 0xEF ? 2
                  : c >= 0xF0 && c <= 0xF4 ? 3
                                           : 0;
    if (!more || i + more >= len)
      return 0;
    unsigned char low = c == 0xE0 ? 0xA0 : c == 0xF0 ? 0x90 : 0x80;
    unsigned char high = c == 0xED ? 0x9F : c == 0xF4 ? 0x8F : 0xBF;
    if (b[i + 1] < low || b[i + 1] > high)
      return 0;
    for (size_t k = 2; k <= more; k++)
      if ((b[i + k] & 0xC0) != 0x80)
        return 0;
    i += more + 1;
  }
  return 1;
}

IrisOption *iris_bytes_text(IrisList *bytes) {
  size_t len = bytes ? bytes->len : 0;
  char *text = (char *)xmalloc(len + 1);
  if (len && IRIS_READ_FLAG(&bytes->elem_kind) == 3)
    memcpy(text, bytes->raw_data, len);
  else
    for (size_t i = 0; i < len; i++)
      text[i] = (char)iris_list_get_i64(bytes, (int64_t)i);
  text[len] = '\0';
  if (bytes_are_text((const unsigned char *)text, len))
    return iris_make_some(box_owned_str(text));
  xfree(text);
  return iris_make_none();
}

/* The whole file, with a zero byte after its end. NULL when it cannot be read.
 * (Reads to the end: some files, as those in /proc, have no size.) */
static char *file_bytes(const char *path, size_t *size) {
  FILE *f = path ? fopen(path, "rb") : NULL;
  if (!f)
    return NULL;
  size_t cap = 65536, len = 0, n;
  char *bytes = (char *)xmalloc(cap + 1);
  while ((n = fread(bytes + len, 1, cap - len, f)) > 0) {
    len += n;
    if (len == cap) {
      cap *= 2;
      bytes = (char *)xrealloc(bytes, cap + 1);
    }
  }
  int whole = !ferror(f);
  fclose(f);
  if (!whole) {
    xfree(bytes);
    return NULL;
  }
  bytes[len] = '\0';
  *size = len;
  return bytes;
}

/* "cannot read x: no such file"; the interpreter says the same. */
static IrisResult *file_refused(const char *doing, const char *path,
                                const char *why) {
  size_t size = strlen(doing) + strlen(path) + strlen(why) + 12;
  char *text = (char *)xmalloc(size);
  snprintf(text, size, "cannot %s %s: %s", doing, path, why);
  IrisResult *failed = iris_make_err(iris_box_str(text));
  xfree(text);
  return failed;
}

/* The same, with the reason in `errno`. */
static IrisResult *file_failed(const char *doing, const char *path,
                               const char *missing) {
  return file_refused(doing, path,
                      errno == ENOENT   ? missing
                      : errno == EACCES ? "access denied"
                                        : strerror(errno));
}

IrisResult *iris_file_read_all(const char *path) {
  iris_sandbox_require_fs_read(path);
  const char *staged = iris_tx_staged_read(path);
  if (staged)
    return iris_make_ok(iris_box_str(staged));
  size_t size = 0;
  char *text = file_bytes(path, &size);
  if (!text)
    return file_failed("read", path, "no such file");
  if (strlen(text) != size) { /* text ends at a zero byte: do not hide the rest */
    xfree(text);
    return file_refused(
        "read", path,
        "the file is not text: it holds a zero byte (use file_read_bytes)");
  }
  IrisVal *contents = iris_box_str(text);
  xfree(text);
  return iris_make_ok(contents);
}

/* Copies a file byte for byte. 0 when done, 1 when `from` cannot be read, 2
 * when `to` cannot be written whole, 3 when a transaction, which holds its
 * files as text, meets a zero byte. */
int64_t iris_fs_copy(const char *from, const char *to) {
  iris_sandbox_require_fs_read(from);
  const char *staged = iris_tx_staged_read(from);
  size_t size = staged ? strlen(staged) : 0;
  char *bytes = staged ? xstrdup(staged) : NULL;
  if (!staged) {
    bytes = file_bytes(from, &size);
    if (!bytes)
      return 1;
  }
  iris_sandbox_require_fs_write_bytes(to, (int64_t)size);
  int64_t outcome = 0;
  if (iris_tx_top) {
    if (strlen(bytes) == size)
      iris_tx_stage_write(to, bytes);
    else
      outcome = 3;
  } else {
    FILE *f = fopen(to, "wb");
    size_t written = f ? fwrite(bytes, 1, size, f) : 0;
    int closed = f && fclose(f) == 0;
    if (!closed || written != size)
      outcome = 2;
  }
  xfree(bytes);
  return outcome;
}

/* Deletes a file. 0 when done, 1 when there is none, 2 for a folder, 3 when
 * the system refuses (in use, not permitted), 4 inside a transaction, which
 * could not take it back. A link is deleted, not what it leads to. */
int64_t iris_fs_delete(const char *path) {
  iris_sandbox_require_fs_write(path);
  if (iris_tx_top)
    return 4;
  int exists = 0, is_dir = 0;
  if (!iris_tx_path_state(path, &exists, &is_dir))
    return 3;
  if (!exists || is_dir)
    return exists ? 2 : 1;
#if defined(_WIN32)
  /* Somebody may have it open for a moment: see iris_tx_replace_file. */
  for (DWORD wait = 1; remove(path) != 0; wait *= 2) {
    DWORD error = GetLastError();
    if (wait > 1024 ||
        (error != ERROR_SHARING_VIOLATION && error != ERROR_LOCK_VIOLATION))
      return 3;
    Sleep(wait);
  }
#elif defined(__wasm__)
  if (remove(path) != 0)
    return 3;
#else
  if (unlink(path) != 0)
    return errno == ENOENT ? 1 : 3;
#endif
  return 0;
}

/* Moves `from` to `to` where nothing is, in one step: nobody's file is lost,
 * also when it appears at the same moment. 0, 3 when something is there, 4. */
static int64_t move_to_free_place(const char *from, const char *to) {
#if defined(_WIN32)
  for (DWORD wait = 1;; wait *= 2) {
    if (MoveFileExA(from, to, MOVEFILE_WRITE_THROUGH))
      return 0;
    DWORD error = GetLastError();
    if (error == ERROR_ALREADY_EXISTS || error == ERROR_FILE_EXISTS)
      return 3;
    if (wait > 1024 ||
        (error != ERROR_SHARING_VIOLATION && error != ERROR_LOCK_VIOLATION))
      return 4;
    Sleep(wait);
  }
#else
#if !defined(__wasm__)
  /* A second name for the file, and then the first one goes. */
  if (linkat(AT_FDCWD, from, AT_FDCWD, to, 0) == 0) {
    if (unlink(from) == 0)
      return 0;
    (void)unlink(to);
    return 4;
  }
  if (errno == EEXIST)
    return 3;
  if (errno == EXDEV || errno == ENOENT || errno == EACCES)
    return 4;
#endif
  /* A disk without second names. */
  int exists = 0, is_dir = 0;
  if (!iris_tx_path_state(to, &exists, &is_dir))
    return 4;
  if (exists)
    return 3;
  return rename(from, to) == 0 ? 0 : 4;
#endif
}

/* Moves a file on one drive. 0 when done, 1 when there is no `from`, 2 when
 * one of the two is a folder, 3 when `to` is there and `replace` is 0, 4 when
 * the system refuses (in use, not permitted, another drive), 5 inside a
 * transaction. */
int64_t iris_fs_move(const char *from, const char *to, int64_t replace) {
  iris_sandbox_require_fs_read(from);
  iris_sandbox_require_fs_write(from);
  iris_sandbox_require_fs_write(to);
  if (iris_tx_top)
    return 5;
  int exists = 0, is_dir = 0;
  if (!iris_tx_path_state(from, &exists, &is_dir))
    return 4;
  if (!exists || is_dir)
    return exists ? 2 : 1;
  if (!iris_tx_path_state(to, &exists, &is_dir))
    return 4;
  if (exists && is_dir)
    return 2;
  int64_t outcome = replace ? (iris_tx_replace_file(from, to) ? 0 : 4)
                            : move_to_free_place(from, to);
  if (outcome == 0) {
    iris_tx_sync_parent_dir(to);
    iris_tx_sync_parent_dir(from);
  }
  return outcome;
}

/* 0 when the file can be read, 1 when there is none, 2 when it is there and
 * cannot be read (locked, not permitted). */
int64_t iris_fs_text_state(const char *path) {
  iris_sandbox_require_fs_read(path);
  if (iris_tx_staged_read(path))
    return 0;
  FILE *f = fopen(path, "rb");
  if (!f)
    return errno == ENOENT ? 1 : 2;
  fclose(f);
  return 0;
}

/* Gives a file new contents in one step: they are written beside it, sent to
 * the disk and moved into its place, so a stop at any moment leaves the old
 * file or the new one, whole. 1 when done; 0 when not, with the old file
 * untouched. */
int64_t iris_fs_put_text(const char *path, const char *text) {
  size_t size = strlen(text);
  iris_sandbox_require_fs_write_bytes(path, (int64_t)size);
  if (iris_tx_stage_write(path, text))
    return 1;
#if defined(_WIN32) || defined(__wasm__)
  char *target = xstrdup(path);
#else
  char *linked = realpath(path, NULL); /* follow a link; do not replace it */
  char *target = xstrdup(linked ? linked : path);
  free(linked);
#endif
#if defined(_WIN32)
  unsigned long pid = (unsigned long)GetCurrentProcessId();
#elif defined(__wasm__)
  unsigned long pid = 1;
#else
  unsigned long pid = (unsigned long)getpid();
#endif
  char *temp =
      iris_tx_sibling_path(target, "put", pid, iris_tx_next_id(), 0);
  int done = iris_tx_write_synced(temp, text, size);
#if !defined(_WIN32) && !defined(__wasm__)
  struct stat st;
  if (done && stat(target, &st) == 0)
    (void)chmod(temp, st.st_mode & 07777);
#endif
  done = done && iris_tx_replace_file(temp, target);
  if (done)
    iris_tx_sync_parent_dir(target);
  else
    (void)remove(temp);
  xfree(temp);
  xfree(target);
  return done;
}

IrisResult *iris_file_write_all(const char *path, const char *contents) {
  iris_sandbox_require_fs_write_bytes(path,
                                      contents ? (int64_t)strlen(contents) : 0);
  if (iris_tx_stage_write(path, contents)) {
    return iris_make_ok(iris_box_i64((int64_t)strlen(contents)));
  }
  FILE *f = fopen(path, "wb");
  if (!f) {
    return file_failed("write", path, "no such folder");
  }
  size_t len = strlen(contents);
  size_t written = fwrite(contents, 1, len, f);
  /* A full disk may show only when the last bytes are flushed. */
  int closed = fclose(f) == 0;
  if (written != len || !closed) {
    return iris_make_err(iris_box_str("Incomplete write"));
  }
  IrisVal *b = iris_box_i64((int64_t)written);
  IrisResult *r = iris_make_ok(b);
  return r;
}

int iris_file_exists(const char *path) {
  iris_sandbox_require_fs_read(path);
#ifdef _WIN32
  return GetFileAttributesA(path) != INVALID_FILE_ATTRIBUTES;
#else
  struct stat st;
  return stat(path, &st) == 0;
#endif
}

/* The lines of a text file, without their ends ("\n" or "\r\n"); none when
 * it cannot be read or is not text. */
IrisList *iris_file_lines(const char *path) {
  iris_sandbox_require_fs_read(path);
  IrisList *lines = iris_list_new();
  const char *staged = iris_tx_staged_read(path);
  size_t size = staged ? strlen(staged) : 0;
  char *text = staged ? xstrdup(staged) : file_bytes(path, &size);
  if (text && strlen(text) == size) {
    for (char *line = text; *line;) {
      char *end = line + strcspn(line, "\n");
      char *next = *end ? end + 1 : end;
      if (*end && end > line && end[-1] == '\r')
        end--;
      *end = '\0';
      iris_list_push(lines, iris_box_str(line));
      line = next;
    }
  }
  xfree(text);
  return lines;
}

/* Streaming File I/O */

/* A program holds a file by its place in this table and the times that place
 * was used before, so a handle that was closed, or never opened, is refused:
 * it was a `FILE *`, and a second close broke the heap. */
typedef struct {
  FILE *file;
  int64_t round;
  int users;   /* calls that are using it now */
  int device;  /* not a plain file: a serial port, a pipe, a terminal */
  int updates; /* opened with "+": read and written */
  char last;   /* what the last call did: 'r' or 'w' */
} IrisOpenFile;

static IrisOpenFile *open_files = NULL;
static int64_t open_files_len = 0;
static pthread_mutex_t open_files_mu = PTHREAD_MUTEX_INITIALIZER;

static IrisOpenFile *open_file_locked(int64_t handle) {
  int64_t place = handle % (1 << 20) - 1;
  if (handle <= 0 || place < 0 || place >= open_files_len)
    return NULL;
  IrisOpenFile *open = &open_files[place];
  return open->file && open->round == handle >> 20 ? open : NULL;
}

static FILE *open_file(int64_t handle) {
  pthread_mutex_lock(&open_files_mu);
  IrisOpenFile *open = open_file_locked(handle);
  FILE *f = open ? open->file : NULL;
  pthread_mutex_unlock(&open_files_mu);
  return f;
}

/* The file, ready to be read ('r') or written ('w'), until `file_done`. */
static FILE *file_use(int64_t handle, char what, int *device) {
  FILE *f = NULL;
  int turn = 0;
  pthread_mutex_lock(&open_files_mu);
  IrisOpenFile *open = open_file_locked(handle);
  if (open) {
    f = open->file;
    open->users++;
    *device = open->device;
    turn = open->updates && open->last && open->last != what;
    open->last = what;
  }
  pthread_mutex_unlock(&open_files_mu);
  /* C asks for this between reading and writing: without it the write fails.
   * A device has no position; the call still lets it turn around. */
  if (turn && fseek(f, 0, SEEK_CUR) != 0)
    clearerr(f);
  return f;
}

static void file_done(int64_t handle) {
  pthread_mutex_lock(&open_files_mu);
  open_files[handle % (1 << 20) - 1].users--;
  pthread_mutex_unlock(&open_files_mu);
}

/* Modes are "r", "w" and "a", with "+" to both read and write and, after "w",
 * "x" for a file that must be new. Files are always read and written byte for
 * byte: "b" and "t" are allowed and change nothing. */
static int file_mode(const char *mode, char out[8]) {
  int plus = 0, fresh = 0;
  if (!mode || !*mode || !strchr("rwa", *mode))
    return 0;
  for (const char *c = mode + 1; *c; c++) {
    if (*c == '+')
      plus = 1;
    else if (*c == 'x' && *mode == 'w')
      fresh = 1;
    else if (*c != 'b' && *c != 't')
      return 0;
  }
  snprintf(out, 8, "%c%sb%s", *mode, plus ? "+" : "", fresh ? "x" : "");
  return 1;
}

int64_t iris_file_open(const char *path, const char *mode) {
  char how[8];
  if (!path || !file_mode(mode, how))
    return 0;
  int updates = strchr(how, '+') != NULL;
  int want_write = how[0] != 'r' || updates;
  if (how[0] == 'r' || updates)
    iris_sandbox_require_fs_read(path);
  if (want_write)
    iris_sandbox_require_fs_write(path);
  iris_sandbox_require_open_slot();
  FILE *f = fopen(path, how);
  if (!f)
    return 0;
  /* What is written to a device must reach it, and a read takes what is there. */
#ifdef _WIN32
  struct _stat64 st;
  int device = _fstat64(_fileno(f), &st) == 0 && (st.st_mode & _S_IFMT) != _S_IFREG;
#else
  struct stat st;
  int device = fstat(fileno(f), &st) == 0 && !S_ISREG(st.st_mode);
#endif
  if (device)
    setvbuf(f, NULL, _IONBF, 0);
  pthread_mutex_lock(&open_files_mu);
  int64_t place = 0;
  while (place < open_files_len && (open_files[place].file || open_files[place].users))
    place++;
  IrisOpenFile *grown = open_files;
  if (place == open_files_len) {
    grown = place + 2 < 1 << 20
                ? (IrisOpenFile *)realloc(open_files, (size_t)(place + 1) * sizeof *grown)
                : NULL;
    if (grown) {
      open_files = grown;
      open_files_len++;
      memset(&grown[place], 0, sizeof *grown);
    }
  }
  int64_t handle = 0;
  if (grown) {
    IrisOpenFile *open = &open_files[place];
    open->file = f;
    open->round++;
    open->device = device;
    open->updates = updates;
    open->last = 0;
    handle = (open->round << 20) + place + 1;
  }
  pthread_mutex_unlock(&open_files_mu);
  if (!handle) {
    fclose(f);
    return 0;
  }
  iris_sandbox_track_file_open(f, path, want_write);
  return handle;
}

int iris_file_close(int64_t handle) {
  pthread_mutex_lock(&open_files_mu);
  IrisOpenFile *open = open_file_locked(handle);
  FILE *f = open ? open->file : NULL;
  if (open)
    open->file = NULL;
  /* Another thread may be in the middle of a read. */
  while (f && open_files[handle % (1 << 20) - 1].users > 0) {
    pthread_mutex_unlock(&open_files_mu);
    iris_sleep_ms(1);
    pthread_mutex_lock(&open_files_mu);
  }
  pthread_mutex_unlock(&open_files_mu);
  if (!f)
    return 0;
  iris_sandbox_track_file_close(f);
  return fclose(f) == 0 ? 1 : 0;
}

/* Up to `bytes` bytes: fewer at the end of the file, "" after it. */
char *iris_file_read(int64_t handle, int64_t bytes) {
  int device = 0;
  FILE *f = open_file(handle);
  if (f)
    iris_sandbox_require_file_handle_read(f);
  f = bytes > 0 ? file_use(handle, 'r', &device) : NULL;
  size_t cap = f && bytes < 65536 ? (size_t)bytes : f ? 65536 : 0, len = 0;
  char *buf = (char *)xmalloc(cap + 1);
  if (f) {
    size_t n;
    while (len < (size_t)bytes && (n = fread(buf + len, 1, cap - len, f)) > 0) {
      len += n;
      if (len == cap && len < (size_t)bytes) {
        cap = cap * 2 < (size_t)bytes ? cap * 2 : (size_t)bytes;
        buf = (char *)xrealloc(buf, cap + 1);
      }
    }
    /* The end is only for now: more may be written, or arrive. */
    if (len < (size_t)bytes)
      clearerr(f);
    file_done(handle);
  }
  buf[len] = '\0';
  return buf;
}

int iris_file_write(int64_t handle, const char *data) {
  int device = 0;
  size_t len = data ? strlen(data) : 0;
  FILE *f = open_file(handle);
  if (f)
    iris_sandbox_require_file_handle_write(f, (int64_t)len);
  f = data ? file_use(handle, 'w', &device) : NULL;
  if (!f)
    return 0;
  int done = fwrite(data, 1, len, f) == len && (!device || fflush(f) == 0);
  file_done(handle);
  return done;
}

/* Sets up an open serial port: `baud`, 8 data bits, no parity, one stop bit,
 * no flow control, every byte passed on as it is. A read waits up to two
 * seconds for a byte. 0 when it is no serial port or refuses the speed. */
static int serial_setup(FILE *f, int64_t baud) {
#ifdef _WIN32
  HANDLE port = (HANDLE)_get_osfhandle(_fileno(f));
  DCB dcb;
  memset(&dcb, 0, sizeof dcb);
  dcb.DCBlength = sizeof dcb;
  if (baud > 0xFFFFFFFFLL || !GetCommState(port, &dcb))
    return 0;
  dcb.BaudRate = (DWORD)baud;
  dcb.fBinary = TRUE;
  dcb.ByteSize = 8;
  dcb.fParity = FALSE;
  dcb.Parity = NOPARITY;
  dcb.StopBits = ONESTOPBIT;
  dcb.fOutxCtsFlow = dcb.fOutxDsrFlow = dcb.fDsrSensitivity = FALSE;
  dcb.fOutX = dcb.fInX = dcb.fNull = dcb.fErrorChar = dcb.fAbortOnError = FALSE;
  /* On: boards with their own USB stay silent without DTR. */
  dcb.fDtrControl = DTR_CONTROL_ENABLE;
  dcb.fRtsControl = RTS_CONTROL_ENABLE;
  COMMTIMEOUTS waits;
  memset(&waits, 0, sizeof waits);
  waits.ReadTotalTimeoutConstant = 2000;
  waits.WriteTotalTimeoutConstant = 5000;
  return SetCommState(port, &dcb) && SetCommTimeouts(port, &waits);
#elif defined(__wasm__)
  (void)f;
  (void)baud;
  return 0;
#else
  struct termios tio;
  if (tcgetattr(fileno(f), &tio) != 0)
    return 0;
  tio.c_iflag &= ~(tcflag_t)(IGNBRK | BRKINT | PARMRK | ISTRIP | INLCR | IGNCR |
                             ICRNL | IXON | IXOFF);
  tio.c_oflag &= ~(tcflag_t)OPOST;
  tio.c_lflag &= ~(tcflag_t)(ECHO | ECHONL | ICANON | ISIG | IEXTEN);
  tio.c_cflag &= ~(tcflag_t)(CSIZE | PARENB | CSTOPB);
  tio.c_cflag |= CS8 | CREAD | CLOCAL;
  tio.c_cc[VMIN] = 0;
  tio.c_cc[VTIME] = 20;
  speed_t speed = 0;
#define IRIS_BAUD(n)                                                           \
  case n:                                                                      \
    speed = B##n;                                                              \
    break;
  switch (baud) {
    IRIS_BAUD(300)
    IRIS_BAUD(1200)
    IRIS_BAUD(2400)
    IRIS_BAUD(4800)
    IRIS_BAUD(9600)
    IRIS_BAUD(19200)
    IRIS_BAUD(38400)
#ifdef B57600
    IRIS_BAUD(57600)
#endif
#ifdef B115200
    IRIS_BAUD(115200)
#endif
#ifdef B230400
    IRIS_BAUD(230400)
#endif
#ifdef B460800
    IRIS_BAUD(460800)
#endif
#ifdef B500000
    IRIS_BAUD(500000)
#endif
#ifdef B921600
    IRIS_BAUD(921600)
#endif
#ifdef B1000000
    IRIS_BAUD(1000000)
#endif
#ifdef B2000000
    IRIS_BAUD(2000000)
#endif
  }
#undef IRIS_BAUD
  if (speed == 0 || cfsetispeed(&tio, speed) != 0 ||
      cfsetospeed(&tio, speed) != 0 || tcsetattr(fileno(f), TCSANOW, &tio) != 0)
    return 0;
  /* It answers "done" when it could change anything at all. */
  struct termios now;
  return tcgetattr(fileno(f), &now) == 0 && cfgetospeed(&now) == speed;
#endif
}

/* The handle of a serial port, set up; 0 when it cannot be opened, -1 when it
 * is no serial port or refuses the speed. */
int64_t iris_serial_open(const char *port, int64_t baud) {
  char name[300];
  snprintf(name, sizeof name, "%s", port ? port : "");
#ifdef _WIN32
  /* From COM10 on, only the long form names a port. */
  if (_strnicmp(name, "COM", 3) == 0 && strlen(name) < 8)
    snprintf(name, sizeof name, "\\\\.\\%s", port);
#endif
  int64_t handle = iris_file_open(name, "r+");
  int device = 0;
  FILE *f = handle ? file_use(handle, 'r', &device) : NULL;
  if (!f)
    return 0;
  int ready = device && serial_setup(f, baud);
  file_done(handle);
  if (ready)
    return handle;
  iris_file_close(handle);
  return -1;
}

/* Waits until a read of a port or a pipe gives a byte at once, or `wait_ms`
 * are over. */
static int device_has_bytes(FILE *f, int64_t wait_ms) {
#ifdef _WIN32
  HANDLE handle = (HANDLE)_get_osfhandle(_fileno(f));
  ULONGLONG until = GetTickCount64() + (ULONGLONG)wait_ms;
  for (;;) {
    COMSTAT port;
    DWORD errors = 0, waiting = 0;
    if (ClearCommError(handle, &errors, &port))
      waiting = port.cbInQue;
    else if (!PeekNamedPipe(handle, NULL, 0, NULL, &waiting, NULL))
      return 1; /* the read will tell */
    if (waiting > 0 || GetTickCount64() >= until)
      return waiting > 0;
    Sleep(1);
  }
#elif defined(__wasm__)
  (void)f;
  (void)wait_ms;
  return 1;
#else
  struct pollfd ready = {fileno(f), POLLIN, 0};
  return poll(&ready, 1, wait_ms > INT_MAX ? INT_MAX : (int)wait_ms) > 0;
#endif
}

/* At most `most` bytes that a port or a pipe has, after waiting at most
 * `wait_ms` for the first; the next bytes of a plain file. */
IrisList *iris_serial_receive(int64_t handle, int64_t most, int64_t wait_ms) {
  IrisList *bytes = iris_list_new();
  int device = 0;
  FILE *f = open_file(handle);
  if (f)
    iris_sandbox_require_file_handle_read(f);
  f = most > 0 ? file_use(handle, 'r', &device) : NULL;
  if (!f)
    return bytes;
  unsigned char buf[4096];
  size_t cap = most < (int64_t)sizeof buf ? (size_t)most : sizeof buf;
  size_t got = 0;
  if (!device) {
    got = fread(buf, 1, cap, f);
    clearerr(f);
  } else if (device_has_bytes(f, wait_ms > 0 ? wait_ms : 0)) {
#ifdef _WIN32
    int n = _read(_fileno(f), buf, (unsigned)cap);
#else
    ssize_t n = read(fileno(f), buf, cap);
#endif
    got = n > 0 ? (size_t)n : 0;
  }
  file_done(handle);
  for (size_t i = 0; i < got; i++)
    iris_list_push_i64(bytes, (int64_t)buf[i]);
  return bytes;
}

/* Writes bytes of any value: 1 when done. */
int64_t iris_serial_transmit(int64_t handle, IrisList *bytes) {
  int64_t len = iris_list_len(bytes);
  int device = 0;
  FILE *f = open_file(handle);
  if (f)
    iris_sandbox_require_file_handle_write(f, len);
  f = file_use(handle, 'w', &device);
  if (!f)
    return 0;
  unsigned char *raw = (unsigned char *)xmalloc((size_t)len + 1);
  for (int64_t i = 0; i < len; i++)
    raw[i] = (unsigned char)iris_unbox_i64(iris_list_get(bytes, i));
  int done = fwrite(raw, 1, (size_t)len, f) == (size_t)len &&
             (!device || fflush(f) == 0);
  file_done(handle);
  xfree(raw);
  return done;
}

// ---------------------------------------------------------------------------
// Database operations (SQLite via dynamic loading)
// ---------------------------------------------------------------------------

static IRIS_THREAD_LOCAL int64_t iris_http_status = 0;

#ifdef _WIN32
#include <windows.h>
static HMODULE sqlite3_lib = NULL;
#else
#include <dlfcn.h>
static void *sqlite3_lib = NULL;
#endif

// SQLite3 type definitions (avoid requiring sqlite3.h)
typedef struct sqlite3 sqlite3;
typedef struct sqlite3_stmt sqlite3_stmt;
#define SQLITE_OK 0
#define SQLITE_ROW 100
#define SQLITE_DONE 101
#define SQLITE_FLOAT 2

// Function pointer types
typedef int (*fn_sqlite3_open)(const char *, sqlite3 **);
typedef int (*fn_sqlite3_close)(sqlite3 *);
typedef int (*fn_sqlite3_exec)(sqlite3 *, const char *, void *, void *,
                               char **);
typedef int (*fn_sqlite3_prepare_v2)(sqlite3 *, const char *, int,
                                     sqlite3_stmt **, const char **);
typedef int (*fn_sqlite3_step)(sqlite3_stmt *);
typedef int (*fn_sqlite3_finalize)(sqlite3_stmt *);
typedef int (*fn_sqlite3_column_count)(sqlite3_stmt *);
typedef const unsigned char *(*fn_sqlite3_column_text)(sqlite3_stmt *, int);
typedef int (*fn_sqlite3_column_type)(sqlite3_stmt *, int);
typedef double (*fn_sqlite3_column_double)(sqlite3_stmt *, int);
typedef int (*fn_sqlite3_bind_parameter_count)(sqlite3_stmt *);
typedef void (*fn_sqlite3_free)(void *);
typedef const char *(*fn_sqlite3_errmsg)(sqlite3 *);
typedef int (*fn_sqlite3_bind_text)(sqlite3_stmt *, int, const char *, int,
                                    void (*)(void *));
typedef int (*fn_sqlite3_bind_double)(sqlite3_stmt *, int, double);
typedef int (*fn_sqlite3_bind_int64)(sqlite3_stmt *, int, long long);

#ifndef SQLITE_TRANSIENT
#define SQLITE_TRANSIENT ((void (*)(void *)) - 1)
#endif

// Loaded function pointers
static fn_sqlite3_open p_sqlite3_open = NULL;
static fn_sqlite3_close p_sqlite3_close = NULL;
static fn_sqlite3_exec p_sqlite3_exec = NULL;
static fn_sqlite3_prepare_v2 p_sqlite3_prepare_v2 = NULL;
static fn_sqlite3_step p_sqlite3_step = NULL;
static fn_sqlite3_finalize p_sqlite3_finalize = NULL;
static fn_sqlite3_column_count p_sqlite3_column_count = NULL;
static fn_sqlite3_column_text p_sqlite3_column_text = NULL;
static fn_sqlite3_column_type p_sqlite3_column_type = NULL;
static fn_sqlite3_column_double p_sqlite3_column_double = NULL;
static fn_sqlite3_bind_parameter_count p_sqlite3_bind_parameter_count = NULL;
static fn_sqlite3_free p_sqlite3_free = NULL;
static fn_sqlite3_errmsg p_sqlite3_errmsg = NULL;
static fn_sqlite3_bind_text p_sqlite3_bind_text = NULL;
static fn_sqlite3_bind_double p_sqlite3_bind_double = NULL;
static fn_sqlite3_bind_int64 p_sqlite3_bind_int64 = NULL;

static int find_sqlite3(void) {
  if (p_sqlite3_open)
    return 1; // already loaded
#ifdef _WIN32
  char exe_path[4096];
  if (GetModuleFileNameA(NULL, exe_path, 4096)) {
    char *last_slash = strrchr(exe_path, '\\');
    if (!last_slash)
      last_slash = strrchr(exe_path, '/');
    if (last_slash) {
      *last_slash = '\0';
      char dll_path[4096];
      snprintf(dll_path, sizeof(dll_path), "%s\\sqlite3.dll", exe_path);
      sqlite3_lib = LoadLibraryExA(
          dll_path, NULL, 0x00000008 /* LOAD_WITH_ALTERED_SEARCH_PATH */);
      if (!sqlite3_lib) {
        snprintf(dll_path, sizeof(dll_path), "%s\\libsqlite3-0.dll", exe_path);
        sqlite3_lib = LoadLibraryExA(
            dll_path, NULL, 0x00000008 /* LOAD_WITH_ALTERED_SEARCH_PATH */);
      }
    }
  }
  if (!sqlite3_lib)
    sqlite3_lib = LoadLibraryA("sqlite3.dll");
  if (!sqlite3_lib)
    sqlite3_lib = LoadLibraryA("libsqlite3-0.dll");
  /* The one Windows 10 and later include. */
  if (!sqlite3_lib)
    sqlite3_lib = LoadLibraryExA("winsqlite3.dll", NULL,
                                 0x00000800 /* LOAD_LIBRARY_SEARCH_SYSTEM32 */);
  if (!sqlite3_lib)
    sqlite3_lib =
        LoadLibraryExA("C:\\msys64\\ucrt64\\bin\\libsqlite3-0.dll", NULL,
                       0x00000008 /* LOAD_WITH_ALTERED_SEARCH_PATH */);
  if (!sqlite3_lib)
    sqlite3_lib =
        LoadLibraryExA("C:\\msys64\\mingw64\\bin\\libsqlite3-0.dll", NULL,
                       0x00000008 /* LOAD_WITH_ALTERED_SEARCH_PATH */);
  if (!sqlite3_lib)
    return 0;
#define LOAD(name) p_##name = (fn_##name)GetProcAddress(sqlite3_lib, #name)
#else
  sqlite3_lib = dlopen("libsqlite3.so", 1 /* RTLD_LAZY */);
  if (!sqlite3_lib)
    sqlite3_lib = dlopen("libsqlite3.so.0", 1);
  if (!sqlite3_lib)
    sqlite3_lib = dlopen("libsqlite3.dylib", 1);
  if (!sqlite3_lib)
    return 0;
#define LOAD(name) p_##name = (fn_##name)dlsym(sqlite3_lib, #name)
#endif
  LOAD(sqlite3_close);
  LOAD(sqlite3_exec);
  LOAD(sqlite3_prepare_v2);
  LOAD(sqlite3_step);
  LOAD(sqlite3_finalize);
  LOAD(sqlite3_column_count);
  LOAD(sqlite3_column_text);
  LOAD(sqlite3_column_type);
  LOAD(sqlite3_column_double);
  LOAD(sqlite3_bind_parameter_count);
  LOAD(sqlite3_bind_text);
  LOAD(sqlite3_bind_double);
  LOAD(sqlite3_bind_int64);
  LOAD(sqlite3_free);
  LOAD(sqlite3_errmsg);
  LOAD(sqlite3_open);
#undef LOAD
  return p_sqlite3_open ? 1 : 0;
}

/* Two threads may open their first database at the same moment. */
static int iris_load_sqlite3(void) {
  static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
  pthread_mutex_lock(&mu);
  int found = find_sqlite3();
  pthread_mutex_unlock(&mu);
  return found;
}

/* The databases a program has open. A handle is a place in this table plus
 * one, never an address, so a closed or an invented handle fails like any other
 * database error. A place is not used again. A database that is closed while
 * another thread uses it goes when that thread is done.
 *
 * `turn` lets one thread at a time use a connection. SQLite can do that itself,
 * but not every copy of it: the one in macOS is built without. It also keeps the
 * text of an error until the thread that caused it has read it. */
typedef struct {
  sqlite3 *conn;
  pthread_mutex_t *turn;
  int users;
  int closed;
} OpenDb;
static OpenDb *open_dbs = NULL;
static int64_t open_dbs_len = 0, open_dbs_cap = 0;
static pthread_mutex_t open_dbs_mu = PTHREAD_MUTEX_INITIALIZER;

/* Why the last `db_*` call of this thread failed; empty if it did not. */
static IRIS_THREAD_LOCAL char db_failure[512];
static const char *const DB_NO_HANDLE = "no open database has this handle";
static const char *const DB_ONE_STATEMENT = "only one statement can run at a time";
static const char *const DB_VALUES = "there must be one value for each `?`";

static void db_failed(const char *why) {
  snprintf(db_failure, sizeof(db_failure), "%s", why ? why : "");
}
static void db_failed_with(sqlite3 *conn) {
  const char *why = conn && p_sqlite3_errmsg ? p_sqlite3_errmsg(conn) : NULL;
  db_failed(why ? why : "the database reported an error");
}
char *iris_db_error(void) { return xstrdup(db_failure); }

static void db_forget(sqlite3 *conn, pthread_mutex_t *turn) {
  p_sqlite3_close(conn);
  pthread_mutex_destroy(turn);
  free(turn);
}

static sqlite3 *db_acquire(int64_t handle) {
  sqlite3 *conn = NULL;
  pthread_mutex_t *turn = NULL;
  db_failed("");
  pthread_mutex_lock(&open_dbs_mu);
  if (handle > 0 && handle <= open_dbs_len && !open_dbs[handle - 1].closed) {
    conn = open_dbs[handle - 1].conn;
    turn = open_dbs[handle - 1].turn;
    open_dbs[handle - 1].users++;
  }
  pthread_mutex_unlock(&open_dbs_mu);
  if (conn)
    pthread_mutex_lock(turn);
  else
    db_failed(DB_NO_HANDLE);
  return conn;
}

static void db_release(int64_t handle) {
  sqlite3 *last = NULL;
  pthread_mutex_lock(&open_dbs_mu);
  OpenDb *db = &open_dbs[handle - 1];
  pthread_mutex_t *turn = db->turn;
  pthread_mutex_unlock(turn);
  if (--db->users == 0 && db->closed) {
    last = db->conn;
    db->conn = NULL;
  }
  pthread_mutex_unlock(&open_dbs_mu);
  if (last)
    db_forget(last, turn);
}

int64_t iris_db_open(const char *path) {
  iris_sandbox_require_ffi("sqlite3");
  if (path && strcmp(path, ":memory:") != 0) {
    iris_sandbox_require_fs_read(path);
    iris_sandbox_require_fs_write(path);
  }
  db_failed("");
  if (!iris_load_sqlite3()) {
    db_failed("SQLite was not found on this machine");
    return 0;
  }
  sqlite3 *conn = NULL;
  if (p_sqlite3_open(path, &conn) != SQLITE_OK) {
    db_failed_with(conn);
    if (conn)
      p_sqlite3_close(conn);
    return 0;
  }
  int64_t handle = 0;
  pthread_mutex_t *turn = (pthread_mutex_t *)malloc(sizeof(pthread_mutex_t));
  if (!turn) {
    db_failed("out of memory");
    p_sqlite3_close(conn);
    return 0;
  }
  pthread_mutex_init(turn, NULL);
  pthread_mutex_lock(&open_dbs_mu);
  if (open_dbs_len == open_dbs_cap) {
    int64_t cap = open_dbs_cap ? open_dbs_cap * 2 : 8;
    OpenDb *grown =
        (OpenDb *)realloc(open_dbs, (size_t)cap * sizeof(OpenDb));
    if (grown) {
      open_dbs = grown;
      open_dbs_cap = cap;
    }
  }
  if (open_dbs_len < open_dbs_cap) {
    open_dbs[open_dbs_len].conn = conn;
    open_dbs[open_dbs_len].turn = turn;
    open_dbs[open_dbs_len].users = 0;
    open_dbs[open_dbs_len].closed = 0;
    handle = ++open_dbs_len;
  }
  pthread_mutex_unlock(&open_dbs_mu);
  if (!handle) {
    db_failed("out of memory");
    db_forget(conn, turn);
  }
  return handle;
}

int64_t iris_db_exec(int64_t db, const char *sql) {
  sqlite3 *conn = db_acquire(db);
  if (!conn)
    return -1;
  char *err = NULL;
  int rc = p_sqlite3_exec(conn, sql, NULL, NULL, &err);
  if (rc != SQLITE_OK)
    db_failed_with(conn);
  if (err)
    p_sqlite3_free(err);
  db_release(db);
  return rc == SQLITE_OK ? 0 : -1;
}

/* The one statement of `sql`, or NULL. More than one is a failure: only the
 * first would run. */
static sqlite3_stmt *db_single(sqlite3 *conn, const char *sql) {
  sqlite3_stmt *stmt = NULL;
  const char *rest = NULL;
  if (p_sqlite3_prepare_v2(conn, sql, -1, &stmt, &rest) != SQLITE_OK) {
    db_failed_with(conn);
    return NULL;
  }
  if (!stmt) {
    db_failed("there is no statement to run");
    return NULL;
  }
  while (rest && *rest) {
    sqlite3_stmt *next = NULL;
    const char *from = rest;
    int rc = p_sqlite3_prepare_v2(conn, from, -1, &next, &rest);
    if (rc != SQLITE_OK || next) {
      if (rc != SQLITE_OK)
        db_failed_with(conn);
      else
        db_failed(DB_ONE_STATEMENT);
      if (next)
        p_sqlite3_finalize(next);
      p_sqlite3_finalize(stmt);
      return NULL;
    }
    if (rest == from)
      break;
  }
  return stmt;
}

/* Gives a statement the values for its `?`, one for each: whole numbers and
 * `bool` as INTEGER, floats as REAL, anything else as its text. */
static int db_bind(sqlite3_stmt *stmt, IrisList *params) {
  int count = params ? (int)iris_list_len(params) : 0;
  if (count != p_sqlite3_bind_parameter_count(stmt)) {
    db_failed(DB_VALUES);
    return 0;
  }
  for (int i = 0; i < count; i++) {
    IrisVal *v = iris_list_get(params, i);
    int rc;
    if (v && !iris_is_immediate_tag(v) &&
        (v->tag == IRIS_TAG_I64 || v->tag == IRIS_TAG_U64)) {
      rc = p_sqlite3_bind_int64(stmt, i + 1, (long long)v->i64);
    } else if (v && !iris_is_immediate_tag(v) && v->tag == IRIS_TAG_I32) {
      rc = p_sqlite3_bind_int64(stmt, i + 1, (long long)v->i32);
    } else if (v && !iris_is_immediate_tag(v) && v->tag == IRIS_TAG_BOOL) {
      rc = p_sqlite3_bind_int64(stmt, i + 1, v->boolean ? 1 : 0);
    } else if (v && !iris_is_immediate_tag(v) && v->tag == IRIS_TAG_F64) {
      rc = p_sqlite3_bind_double(stmt, i + 1, v->f64);
    } else if (v && !iris_is_immediate_tag(v) && v->tag == IRIS_TAG_F32) {
      rc = p_sqlite3_bind_double(stmt, i + 1, (double)v->f32);
    } else if (v && !iris_is_immediate_tag(v) && v->tag == IRIS_TAG_STR) {
      const char *txt = iris_unbox_str(v);
      rc = p_sqlite3_bind_text(stmt, i + 1, txt ? txt : "", -1,
                               SQLITE_TRANSIENT);
    } else {
      char *shown = iris_value_to_str(v);
      rc = p_sqlite3_bind_text(stmt, i + 1, shown ? shown : "", -1,
                               SQLITE_TRANSIENT);
      if (shown)
        xfree(shown);
    }
    if (rc != SQLITE_OK) {
      db_failed("a value could not be given to the statement");
      return 0;
    }
  }
  return 1;
}

/* The text of a column. SQLite writes a REAL with 15 digits, which is not
 * always the same number, so a REAL gets IRIS's text; a whole one keeps its
 * `.0`, as in SQLite. */
static IrisVal *db_column(sqlite3_stmt *stmt, int i) {
  if (p_sqlite3_column_type(stmt, i) == SQLITE_FLOAT) {
    char shown[404];
    iris_format_float(p_sqlite3_column_double(stmt, i), 0, shown, 400);
    if (shown[strspn(shown, "-0123456789")] == '\0')
      strcat(shown, ".0");
    return iris_box_str(shown);
  }
  const unsigned char *txt = p_sqlite3_column_text(stmt, i);
  return iris_box_str(txt ? (const char *)txt : "");
}

static IrisList *db_rows(int64_t db, const char *sql, IrisList *params) {
  IrisList *rows = iris_list_new();
  sqlite3 *conn = db_acquire(db);
  if (!conn)
    return rows;
  sqlite3_stmt *stmt = db_single(conn, sql);
  if (stmt && db_bind(stmt, params)) {
    int ncols = p_sqlite3_column_count(stmt), rc;
    while ((rc = p_sqlite3_step(stmt)) == SQLITE_ROW) {
      IrisList *row = iris_list_new();
      for (int i = 0; i < ncols; i++)
        iris_list_push(row, db_column(stmt, i));
      iris_list_push(rows, iris_box_list(row));
    }
    if (rc != SQLITE_DONE)
      db_failed_with(conn);
  }
  if (stmt)
    p_sqlite3_finalize(stmt);
  db_release(db);
  return rows;
}

IrisList *iris_db_query(int64_t db, const char *sql) {
  return db_rows(db, sql, NULL);
}

IrisList *iris_db_query_params(int64_t db, const char *sql, IrisList *params) {
  return db_rows(db, sql, params);
}

int64_t iris_db_exec_params(int64_t db, const char *sql, IrisList *params) {
  sqlite3 *conn = db_acquire(db);
  if (!conn)
    return -1;
  int done = 0;
  sqlite3_stmt *stmt = db_single(conn, sql);
  if (stmt && db_bind(stmt, params)) {
    int rc = p_sqlite3_step(stmt);
    done = rc == SQLITE_DONE || rc == SQLITE_ROW;
    if (!done)
      db_failed_with(conn);
  }
  if (stmt)
    p_sqlite3_finalize(stmt);
  db_release(db);
  return done ? 0 : -1;
}

int64_t iris_db_close(int64_t db) {
  sqlite3 *last = NULL;
  pthread_mutex_t *turn = NULL;
  int open = 0;
  pthread_mutex_lock(&open_dbs_mu);
  if (db > 0 && db <= open_dbs_len && !open_dbs[db - 1].closed) {
    open = 1;
    open_dbs[db - 1].closed = 1;
    if (open_dbs[db - 1].users == 0) {
      last = open_dbs[db - 1].conn;
      turn = open_dbs[db - 1].turn;
      open_dbs[db - 1].conn = NULL;
    }
  }
  pthread_mutex_unlock(&open_dbs_mu);
  db_failed(open ? "" : DB_NO_HANDLE);
  if (last)
    db_forget(last, turn);
  return open ? 0 : -1;
}

// ---------------------------------------------------------------------------
// Process and environment
// ---------------------------------------------------------------------------

static int saved_argc = 0;
static char **saved_argv = NULL;

/* The program `iris run` and `--emit eval` build is a temporary executable:
 * they name the source file it came from here, so `args()[0]` is that file, as
 * in the interpreter. Read once and removed, so a program this one starts
 * keeps its own name. */
static const char *program_path_override(void) {
  static char path[4096];
  const char *given = getenv("IRIS_PROGRAM_PATH");
  if (!given || !*given || strlen(given) >= sizeof(path))
    return NULL;
  strcpy(path, given);
#ifdef _WIN32
  _wputenv_s(L"IRIS_PROGRAM_PATH", L"");
  SetEnvironmentVariableW(L"IRIS_PROGRAM_PATH", NULL);
#else
  unsetenv("IRIS_PROGRAM_PATH");
#endif
  return path;
}

static int iris_is_program;
void iris_set_argv(int argc, char **argv) {
  iris_is_program = 1;
  const char *path = program_path_override();
#ifdef _WIN32
  win_console_start();
  win_arguments(&argc, &argv);
#endif
  saved_argc = argc;
  saved_argv = argv;
  if (path && argc > 0) {
    char **own = malloc(sizeof(char *) * ((size_t)argc + 1));
    if (own) {
      memcpy(own, argv, sizeof(char *) * (size_t)argc);
      own[0] = (char *)path;
      own[argc] = NULL;
      saved_argv = own;
    }
  }
}

IrisList *iris_process_args(void) {
  IrisList *r = iris_list_new();
  if (!saved_argv)
    return r;
  for (int i = 0; i < saved_argc; i++)
    iris_list_push(r, iris_box_str(saved_argv[i]));
  return r;
}

IrisOption *iris_env_var(const char *key) {
#ifdef _WIN32
  const char *v = getenv(key);
  if (!v) {
    if (_stricmp(key, "PATH") == 0) {
      v = getenv("Path");
      if (!v)
        v = getenv("path");
    }
  }
#else
  const char *v = getenv(key);
#endif
  if (v) {
    return iris_make_some(iris_box_str(v));
  } else {
    return iris_make_none();
  }
}

// ---------------------------------------------------------------------------
// Channels and concurrency
// ---------------------------------------------------------------------------

#define CHAN_INIT_CAP 64u

/* Native async executor. `spawn` and lowered `async def` jobs share this
 * queue instead of creating one OS thread per task. A thread about to wait on
 * an empty channel while every worker is busy starts another worker, so nested
 * waits cannot exhaust the pool. It does not run the queued job itself: that
 * job may be waiting for this very thread to continue (a worker answering
 * requests sent by the thread that spawned it), and both would wait forever.
 * Only at IRIS_ASYNC_MAX_WORKERS does a waiting thread run a job inline. */
typedef struct IrisAsyncJob {
  void *(*fn)(void *);
  void *arg;
  IrisHandlerFrame *handlers; /* in force where it was spawned */
  struct IrisAsyncJob *next;
} IrisAsyncJob;

static void iris_async_run(IrisAsyncJob *job) {
  IrisHandlerFrame *before = iris_handlers;
  iris_handlers = job->handlers;
  job->fn(job->arg);
  iris_handlers_drop(iris_handlers);
  iris_handlers = before;
  mem_settle_counts();
  iris_atom_add_i64(&gc_parallel_work, -1);
  free(job);
}

static pthread_mutex_t iris_async_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t iris_async_ready = PTHREAD_COND_INITIALIZER;
static IrisAsyncJob *iris_async_head = NULL;
static IrisAsyncJob *iris_async_tail = NULL;
static int64_t iris_async_depth = 0;
static int64_t iris_async_workers = 0;
/* Workers waiting for a job. */
static int64_t iris_async_idle = 0;
static int iris_async_started = 0;
#define IRIS_ASYNC_MAX_WORKERS 256
/* The workers that stay; one more than these goes when it has had nothing to
 * do for a while. A burst of waiting jobs used to leave up to 256 threads. */
static int64_t iris_async_base = 0;
#define IRIS_ASYNC_IDLE_MS 2000
static void iris_timespec_after_ms(struct timespec *ts, int64_t ms);
static int64_t iris_hw_threads(void);

static int iris_async_try_run_one(void) {
  IrisAsyncJob *job = NULL;
  pthread_mutex_lock(&iris_async_mu);
  if (iris_async_head) {
    job = iris_async_head;
    iris_async_head = job->next;
    if (!iris_async_head)
      iris_async_tail = NULL;
    iris_async_depth--;
  }
  pthread_mutex_unlock(&iris_async_mu);
  if (!job)
    return 0;
  IrisUiPool *saved_pool = iris_active_ui_pool;
  iris_active_ui_pool = NULL;
  iris_async_run(job);
  iris_active_ui_pool = saved_pool;
  return 1;
}

/* `main` has ended, and threads had a moment to finish. */
static int iris_program_ended = 0;

#if defined(__MINGW32__)
/* winpthreads tears down its thread-local state at process exit. Wake and
 * join the idle workers before that happens. Never wait indefinitely for
 * user code in a detached task (it may be blocked on the exiting thread). */
static pthread_t iris_async_threads[IRIS_ASYNC_MAX_WORKERS];
static int iris_async_created;
static int iris_async_stopping;

/* A worker that stops early is not one to wait for at the end. Called with
 * the lock held. */
static void iris_async_forget_self(void) {
  for (int i = 0; i < iris_async_created; i++) {
    if (pthread_equal(iris_async_threads[i], pthread_self())) {
      iris_async_threads[i] = iris_async_threads[--iris_async_created];
      pthread_detach(pthread_self());
      return;
    }
  }
}

/* winpthreads gives its thread slot back when the program ends (since r777 of
 * mingw-w64 14). A thread that uses it after that ends the whole program with
 * abort(), after everything was done. So a thread that is still at work then
 * stops where it is, and Windows ends it with the program. */
static DWORD win_ending_thread;
static void win_park(int unused) {
  (void)unused;
  signal(SIGABRT, win_park); /* it was reset */
  if (GetCurrentThreadId() != win_ending_thread)
    for (;;)
      Sleep(INFINITE);
  signal(SIGABRT, SIG_DFL);
}
static void win_park_late_threads(void) {
  win_ending_thread = GetCurrentThreadId();
  signal(SIGABRT, win_park);
}

static void iris_async_shutdown(void) {
  pthread_mutex_lock(&iris_async_mu);
  iris_async_stopping = 1;
  pthread_cond_broadcast(&iris_async_ready);
  int count = iris_async_created;
  pthread_mutex_unlock(&iris_async_mu);

  /* `iris_end_program` has given them their time: those that only wait for work
   * go at once. */
  win_park_late_threads();
  ULONGLONG deadline = GetTickCount64() + (iris_program_ended ? 100 : 1000);
  for (int i = 0; i < count; ++i) {
    pthread_t thread = iris_async_threads[i];
    if (pthread_equal(thread, pthread_self()))
      continue;
    ULONGLONG now = GetTickCount64();
    DWORD wait_ms = now < deadline ? (DWORD)(deadline - now) : 0;
    HANDLE handle = (HANDLE)pthread_gethandle(thread);
    if (handle && WaitForSingleObject(handle, wait_ms) == WAIT_OBJECT_0)
      pthread_join(thread, NULL);
  }
}
#else
#define iris_async_stopping 0
static void iris_async_forget_self(void) {}
#endif

static void *iris_async_worker(void *unused) {
  (void)unused;
  for (;;) {
    pthread_mutex_lock(&iris_async_mu);
    iris_async_idle++;
    while (!iris_async_head && !iris_async_stopping) {
      if (iris_async_workers <= iris_async_base) {
        pthread_cond_wait(&iris_async_ready, &iris_async_mu);
        continue;
      }
      struct timespec until;
      iris_timespec_after_ms(&until, IRIS_ASYNC_IDLE_MS);
      int rc = pthread_cond_timedwait(&iris_async_ready, &iris_async_mu, &until);
      if (rc != 0 && !iris_async_head && !iris_async_stopping &&
          iris_async_workers > iris_async_base) {
        iris_async_idle--;
        iris_async_workers--;
        iris_async_forget_self();
        pthread_mutex_unlock(&iris_async_mu);
        return NULL;
      }
    }
    iris_async_idle--;
    if (iris_async_stopping) {
      pthread_mutex_unlock(&iris_async_mu);
      return NULL;
    }
    IrisAsyncJob *job = iris_async_head;
    iris_async_head = job->next;
    if (!iris_async_head)
      iris_async_tail = NULL;
    iris_async_depth--;
    pthread_mutex_unlock(&iris_async_mu);
    iris_async_run(job);
  }
  return NULL;
}

static void iris_async_start(void) {
  iris_runtime_enable_mt();
  pthread_mutex_lock(&iris_async_mu);
  if (iris_async_started) {
    pthread_mutex_unlock(&iris_async_mu);
    return;
  }
  iris_async_started = 1;
  iris_async_workers = iris_hw_threads();
  if (iris_async_workers > 32)
    iris_async_workers = 32;
  iris_async_base = iris_async_workers;
#if defined(__MINGW32__)
  atexit(iris_async_shutdown);
#else
  pthread_mutex_unlock(&iris_async_mu);
#endif
  for (int64_t i = 0; i < iris_async_workers; i++) {
    pthread_t worker;
    if (pthread_create(&worker, NULL, iris_async_worker, NULL) == 0) {
#if defined(__MINGW32__)
      iris_async_threads[iris_async_created++] = worker;
#else
      pthread_detach(worker);
#endif
    }
  }
#if defined(__MINGW32__)
  pthread_mutex_unlock(&iris_async_mu);
#endif
}

/* If queued jobs outnumber the idle workers, starts one more worker for them;
 * returns 1 only when the pool is at its limit. */
static int iris_async_add_worker(void) {
  int start = 0;
  int at_limit = 0;
  pthread_mutex_lock(&iris_async_mu);
  if (iris_async_started && !iris_async_stopping && iris_async_depth > iris_async_idle) {
    if (iris_async_workers < IRIS_ASYNC_MAX_WORKERS) {
      iris_async_workers++;
      start = 1;
    } else {
      at_limit = 1;
    }
  }
#if defined(__MINGW32__)
  if (start) {
    pthread_t worker;
    if (pthread_create(&worker, NULL, iris_async_worker, NULL) == 0) {
      iris_async_threads[iris_async_created++] = worker;
    } else {
      iris_async_workers--;
      at_limit = 1;
    }
  }
  pthread_mutex_unlock(&iris_async_mu);
#else
  pthread_mutex_unlock(&iris_async_mu);
  if (start) {
    pthread_t worker;
    if (pthread_create(&worker, NULL, iris_async_worker, NULL) == 0) {
      pthread_detach(worker);
      return 0;
    }
    pthread_mutex_lock(&iris_async_mu);
    iris_async_workers--;
    pthread_mutex_unlock(&iris_async_mu);
    at_limit = 1;
  }
#endif
  return at_limit;
}

/* Called by a thread about to wait; returns 1 only when the pool is at its
 * limit and this thread ran a queued job instead. */
static int iris_async_keep_jobs_moving(void) {
  return iris_async_add_worker() ? iris_async_try_run_one() : 0;
}

static void chan_grow(IrisChannel *c) {
  size_t new_cap = c->cap * 2;
  if (c->max_cap > 0 && (uint64_t)c->max_cap < new_cap)
    new_cap = (size_t)c->max_cap;
  size_t bytes = allocation_bytes(new_cap, sizeof(IrisVal *));
  IrisUiPool *saved_pool = iris_active_ui_pool;
  iris_active_ui_pool = NULL;
  IrisVal **new_buf = xmalloc(bytes);
  iris_active_ui_pool = saved_pool;
  for (size_t i = 0; i < c->count; i++) {
    new_buf[i] = c->buf[(c->head + i) % c->cap];
  }
  xfree(c->buf);
  c->buf = new_buf;
  c->cap = new_cap;
  c->head = 0;
  c->tail = c->count;
}

/* WASM pthread_create override: runs fn(arg) synchronously since
   WASI preview 1 has no threading. The declaration is in iris_runtime.h
   as a macro redirect; the prototype uses void* to avoid requiring
   pthread_t at header inclusion time. */
#if defined(__wasm__)
int iris_wasm_pthread_create(void *t, const void *a, void *(*fn)(void *),
                             void *arg) {
  (void)a;
  if (t)
    *(pthread_t *)t = NULL;
  if (fn)
    fn(arg);
  return 0;
}
#endif

/* Idle task executors (see iris_async_block_on) sleep until their next timer
 * or until any thread sends on a channel. Every send bumps the epoch; an
 * executor reads it before checking its leaves and sleeps only while it is
 * unchanged, so no send is missed. */
static int64_t iris_async_wakeup_fd(void);
static void iris_async_wakeup_signal(void);
static void iris_async_wakeup_drain(void);

static int64_t iris_exec_wake_epoch = 0;
static int64_t iris_exec_idle_waiters = 0;
static pthread_mutex_t iris_exec_wake_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t iris_exec_wake_cv = PTHREAD_COND_INITIALIZER;

/* All wake state is guarded by iris_exec_wake_mu (portable to MSVC, which
 * has no __atomic builtins; uncontended, the lock is cheap next to a send). */
static void iris_exec_notify(void) {
  pthread_mutex_lock(&iris_exec_wake_mu);
  iris_exec_wake_epoch++;
  if (iris_exec_idle_waiters > 0)
    pthread_cond_broadcast(&iris_exec_wake_cv);
  pthread_mutex_unlock(&iris_exec_wake_mu);
  iris_async_wakeup_signal();
}

static int64_t iris_exec_epoch(void) {
  pthread_mutex_lock(&iris_exec_wake_mu);
  int64_t epoch = iris_exec_wake_epoch;
  pthread_mutex_unlock(&iris_exec_wake_mu);
  return epoch;
}

/* The absolute CLOCK_REALTIME time `ms` milliseconds from now, as the pthread
 * timed waits expect. */
static void iris_timespec_after_ms(struct timespec *ts, int64_t ms) {
#if defined(_WIN32) || defined(_WIN64)
  FILETIME ft;
  GetSystemTimeAsFileTime(&ft);
  ULARGE_INTEGER uli;
  uli.LowPart = ft.dwLowDateTime;
  uli.HighPart = ft.dwHighDateTime;
  /* FILETIME counts from 1601; pthread timeouts from the Unix epoch. */
  uint64_t unix_100ns = uli.QuadPart - 116444736000000000ULL;
  uint64_t ns_total = unix_100ns * 100 + (uint64_t)ms * 1000000;
  ts->tv_sec = (time_t)(ns_total / 1000000000);
  ts->tv_nsec = (long)(ns_total % 1000000000);
#else
  clock_gettime(CLOCK_REALTIME, ts);
  int64_t ns = ts->tv_nsec + (ms % 1000) * 1000000;
  ts->tv_sec += (ms / 1000) + (ns / 1000000000);
  ts->tv_nsec = ns % 1000000000;
#endif
}

/* Sleep for up to `wait_ms`, or until a channel send after `epoch` was read. */
/* Defined with the task executor: waits on this thread's pending
 * `async_readable` sockets, if it has any. */
static int iris_exec_wait_sockets(int64_t wait_ms);

static void iris_exec_idle_wait(int64_t epoch, int64_t wait_ms) {
  if (wait_ms <= 0)
    return;
  if (iris_exec_wait_sockets(wait_ms))
    return;
#if defined(__wasm__)
  /* Single-threaded: no send can arrive while waiting; just sleep. */
  (void)epoch;
  iris_sleep_ms(wait_ms);
#else
  struct timespec ts;
  iris_timespec_after_ms(&ts, wait_ms);
  pthread_mutex_lock(&iris_exec_wake_mu);
  if (iris_exec_wake_epoch == epoch) {
    iris_exec_idle_waiters++;
    pthread_cond_timedwait(&iris_exec_wake_cv, &iris_exec_wake_mu, &ts);
    iris_exec_idle_waiters--;
  }
  pthread_mutex_unlock(&iris_exec_wake_mu);
#endif
}

/* Defined with the task executor at the end of this file. */
static int iris_exec_step(int64_t *wait_ms);

IrisChannel *iris_chan_new(int64_t capacity) {
  IrisUiPool *saved_pool = iris_active_ui_pool;
  iris_active_ui_pool = NULL;
  IrisChannel *c = xmalloc(sizeof(IrisChannel));
  // Capacity limits queued messages. Allocate backing storage on demand.
  c->cap = capacity > 0 && capacity < CHAN_INIT_CAP ? (size_t)capacity : CHAN_INIT_CAP;
  c->buf = xmalloc(sizeof(IrisVal *) * c->cap);
  iris_active_ui_pool = saved_pool;
  c->head = c->tail = c->count = 0;
  c->max_cap = capacity; // Store intended capacity, -1 if unbounded
  pthread_mutex_init(&c->mu, NULL);
  pthread_cond_init(&c->not_empty, NULL);
  pthread_cond_init(&c->not_full, NULL);
  return c;
}
void iris_chan_send(IrisChannel *c, IrisVal *val) {
  pthread_mutex_lock(&c->mu);
  if (c->max_cap >= 0) {
    while (c->count >= c->max_cap) {
      pthread_cond_wait(&c->not_full, &c->mu);
    }
  }
  if (c->count == c->cap)
    chan_grow(c);
  if (val) {
    IrisUiPool *saved_pool = iris_active_ui_pool;
    iris_active_ui_pool = NULL;
    iris_retain(val);
    iris_active_ui_pool = saved_pool;
  }
  c->buf[c->tail] = val;
  c->tail = (c->tail + 1) % c->cap;
  c->count++;
  pthread_cond_signal(&c->not_empty);
  pthread_mutex_unlock(&c->mu);
  iris_exec_notify();
}
IrisVal *iris_chan_recv(IrisChannel *c) {
  pthread_mutex_lock(&c->mu);
  while (c->count == 0) {
    pthread_mutex_unlock(&c->mu);
    /* Keep this thread's tasks running while waiting, so a task created
     * here can send the value; then make sure queued spawn jobs have a
     * worker to run on. */
    int64_t epoch = iris_exec_epoch();
    int64_t wait_ms = -1;
    IrisUiPool *saved_pool = iris_active_ui_pool;
    iris_active_ui_pool = NULL;
    int stepped = iris_exec_step(&wait_ms) || iris_async_keep_jobs_moving();
    iris_active_ui_pool = saved_pool;
    if (stepped) {
      pthread_mutex_lock(&c->mu);
      continue;
    }
    if (wait_ms >= 0) {
      /* This thread's tasks are sleeping or receiving. */
      iris_exec_idle_wait(epoch, wait_ms);
      pthread_mutex_lock(&c->mu);
      continue;
    }
    pthread_mutex_lock(&c->mu);
    if (c->count == 0)
      pthread_cond_wait(&c->not_empty, &c->mu);
  }
  IrisVal *val = c->buf[c->head];
  c->head = (c->head + 1) % c->cap;
  c->count--;
  if (c->max_cap >= 0)
    pthread_cond_signal(&c->not_full);
  pthread_mutex_unlock(&c->mu);
  return val;
}

int64_t iris_chan_len(IrisChannel *c) {
  if (!c)
    return 0;
  pthread_mutex_lock(&c->mu);
  int64_t len = (int64_t)c->count;
  pthread_mutex_unlock(&c->mu);
  return len;
}

IrisOption *iris_chan_try_recv(IrisChannel *c) {
  if (!c)
    return iris_make_none();
  pthread_mutex_lock(&c->mu);
  if (c->count == 0) {
    pthread_mutex_unlock(&c->mu);
    return iris_make_none();
  }
  IrisVal *val = c->buf[c->head];
  c->head = (c->head + 1) % c->cap;
  c->count--;
  if (c->max_cap >= 0) {
    pthread_cond_signal(&c->not_full);
  }
  pthread_mutex_unlock(&c->mu);

  IrisOption *opt = iris_make_some(val);
  if (val) {
    iris_release(val); // Transfer reference from channel buffer to Option
  }
  return opt;
}

int64_t iris_select(int64_t n, ...) {
  va_list args;
  va_start(args, n);
  for (int64_t i = 0; i < n; i++) {
    IrisChannel *c = va_arg(args, IrisChannel *);
    if (c) {
      pthread_mutex_lock(&c->mu);
      if (c->count > 0) {
        pthread_mutex_unlock(&c->mu);
        va_end(args);
        return i;
      }
      pthread_mutex_unlock(&c->mu);
    }
  }
  va_end(args);
  return -1;
}

int iris_timeout(int64_t ms) {
  iris_sleep_ms(ms);
  return 1;
}
void iris_spawn_fn(void *fn, void *arg) {
#if defined(__wasm__)
  ((void *(*)(void *))fn)(arg);
#else
  iris_async_start();
  IrisAsyncJob *job = (IrisAsyncJob *)malloc(sizeof(IrisAsyncJob));
  if (!job) {
    fprintf(stderr, "iris: out of memory\n");
    iris_fatal();
  }
  job->fn = (void *(*)(void *))fn;
  job->arg = arg;
  job->handlers = iris_handlers;
  iris_handlers_keep(job->handlers);
  job->next = NULL;
  gc_begin_parallel_work();
  pthread_mutex_lock(&iris_async_mu);
  if (iris_async_tail)
    iris_async_tail->next = job;
  else
    iris_async_head = job;
  iris_async_tail = job;
  iris_async_depth++;
  pthread_cond_signal(&iris_async_ready);
  pthread_mutex_unlock(&iris_async_mu);
#endif
}

/* Called when `main` has ended. The threads that it started, and jobs that no
 * thread has taken yet, get up to a second to finish; then the program ends
 * with them, as interpreted. `last` lets go of the program state, which a
 * thread that still runs may be using: then it is left as it is. */
void iris_end_program(void (*last)(void)) {
  int busy = iris_atom_load_i64(&gc_parallel_work) != 0;
#if !defined(__wasm__)
  int64_t waited_ms = 0;
  while (busy && waited_ms < 1000 && !iris_program_ended) {
    iris_async_add_worker();
    int64_t ms = waited_ms < 20 ? 1 : 5;
    iris_sleep_ms(ms);
    waited_ms += ms;
    busy = iris_atom_load_i64(&gc_parallel_work) != 0;
  }
  iris_program_ended = 1;
#endif
  if (!busy && last)
    last();
}

int64_t iris_async_worker_count(void) {
  pthread_mutex_lock(&iris_async_mu);
  int64_t count = iris_async_workers;
  pthread_mutex_unlock(&iris_async_mu);
  return count;
}

int64_t iris_async_queued_tasks(void) {
  pthread_mutex_lock(&iris_async_mu);
  int64_t count = iris_async_depth;
  pthread_mutex_unlock(&iris_async_mu);
  return count;
}

typedef struct {
  void (*fn)(int64_t, void *);
  int64_t i;
  void *arg;
} ParArg;
static void *par_for_worker(void *arg) {
  ParArg *a = (ParArg *)arg;
  a->fn(a->i, a->arg);
  free(a);
  return NULL;
}
/* Worker arguments for a strided share of the iteration space. */
typedef struct {
  void (*fn)(int64_t, void *);
  int64_t start;
  int64_t end;
  int64_t stride;
  void *arg;
  void *errors; /* ParErrors*, or NULL */
  IrisHandlerFrame *handlers;
} ParRangeArg;

/* When the thread starting a `par for` has an error trap, each worker traps
 * its own errors: the first error is kept here and raised on the starting
 * thread after every worker has stopped. */
typedef struct {
  IrisErrorTrap *caller;
  int failed;
  char message[4096];
  pthread_mutex_t mu;
} ParErrors;

static void par_errors_note(ParErrors *e, const char *message) {
  pthread_mutex_lock(&e->mu);
  if (!e->failed) {
    e->failed = 1;
    snprintf(e->message, sizeof e->message, "%s", message);
  }
  pthread_mutex_unlock(&e->mu);
}

/* After the workers: the error one of them hit, raised on this thread. */
static void par_errors_raise(ParErrors *e) {
#if IRIS_ERROR_TRAPS
  if (e->caller && e->failed && iris_current_trap == e->caller) {
    IrisErrorTrap *trap = iris_current_trap;
    iris_current_trap = trap->prev;
    iris_handlers_set((IrisHandlerFrame *)trap->handlers);
    rc_freeing.depth = trap->freeing;
    snprintf(trap->message, sizeof trap->message, "%s", e->message);
    longjmp(trap->jump, 1);
  }
#else
  (void)e;
#endif
}

static void *par_for_range_worker(void *p) {
  ParRangeArg *a = (ParRangeArg *)p;
  iris_handlers = a->handlers; /* the starting thread, which waits, holds it */
#if IRIS_ERROR_TRAPS
  ParErrors *errors = (ParErrors *)a->errors;
  IrisErrorTrap trap;
  if (errors && errors->caller) {
    iris_error_trap_push(&trap);
    if (IRIS_TRAP_SET(&trap)) {
      par_errors_note(errors, trap.message);
      return NULL;
    }
  }
#endif
  for (int64_t i = a->start; i < a->end; i += a->stride) {
#if IRIS_ERROR_TRAPS
    if (errors && errors->failed)
      break;
#endif
    a->fn(i, a->arg);
  }
#if IRIS_ERROR_TRAPS
  if (errors && errors->caller)
    iris_error_trap_pop(&trap);
#endif
  return NULL;
}

static int64_t iris_hw_threads(void) {
#if defined(_WIN32)
  SYSTEM_INFO si;
  GetSystemInfo(&si);
  int64_t n = (int64_t)si.dwNumberOfProcessors;
#elif defined(_SC_NPROCESSORS_ONLN)
  int64_t n = (int64_t)sysconf(_SC_NPROCESSORS_ONLN);
#else
  int64_t n = 4;
#endif
  if (n < 1)
    n = 1;
  if (n > 64)
    n = 64;
  return n;
}

/* ---- The threads of `par for` -----------------------------------------
 *
 * Starting sixteen threads takes longer than many a loop. In a program, the
 * threads of the first `par for` stay and wait for the next one: a short while
 * awake, then asleep. While they work, another `par for` (inside of this one, or
 * on another thread) starts threads of its own. So does a library, which could
 * be unloaded while they wait. */
#define PAR_MOST 64
#define PAR_AWAKE 1500 /* looks before going to sleep: about 20 us */
/* A loop is cut into more shares than there are threads, and a thread takes the
 * next one when it is ready for it. Windows can leave a thread without a core
 * for some milliseconds: it does not hold up the others then. */
#define PAR_CUT 4

typedef struct {
#if defined(_MSC_VER)
  __declspec(align(128))
#else
  __attribute__((aligned(128))) /* none shares a cache line with another */
#endif
  int64_t round; /* counts the loops this thread had a share in */
  pthread_mutex_t mu;
  pthread_cond_t wake;
  pthread_t thread;
} ParHelper;

static int iris_is_program = 0;
static ParHelper par_helpers[PAR_MOST];
static struct {
  int64_t taken, size, left, stopping;
  /* The number of the loop, how many shares it has, and the next one: 32, 16
   * and 16 bits. In one number, so that a thread that comes late cannot take a
   * share of one loop for that of another. */
  int64_t claim;
  void *(*work)(void *);
  char *args;
  size_t arg_size;
  pthread_mutex_t mu;
  pthread_cond_t done;
} par_team = {.mu = PTHREAD_MUTEX_INITIALIZER, .done = PTHREAD_COND_INITIALIZER};

static inline void cpu_pause(void) {
#if (defined(__x86_64__) || defined(__i386__)) && !defined(_MSC_VER)
  __builtin_ia32_pause();
#elif defined(__aarch64__) && !defined(_MSC_VER)
  __asm__ __volatile__("yield");
#elif defined(_WIN32)
  YieldProcessor();
#endif
}

/* Takes shares of the loop while there are any. What `par_team` says about the
 * loop stays until the last share is done, so for a thread that has one. */
static void par_work(void) {
  for (;;) {
    int64_t claim = iris_atom_add_i64(&par_team.claim, 1);
    int64_t next = claim & 0xffff, shares = (claim >> 16) & 0xffff;
    if (next >= shares)
      return;
    par_team.work(par_team.args + (size_t)next * par_team.arg_size);
    if (iris_atom_add_i64(&par_team.left, -1) == 1) {
      pthread_mutex_lock(&par_team.mu);
      pthread_cond_signal(&par_team.done);
      pthread_mutex_unlock(&par_team.mu);
    }
  }
}

static void *par_helper(void *place) {
  int64_t seen = 0;
  ParHelper *h = &par_helpers[(intptr_t)place];
  for (;;) {
    for (int i = 0; i < PAR_AWAKE && iris_atom_load_i64(&h->round) == seen; i++)
      cpu_pause();
    if (iris_atom_load_i64(&h->round) == seen) {
      pthread_mutex_lock(&h->mu);
      while (iris_atom_load_i64(&h->round) == seen)
        pthread_cond_wait(&h->wake, &h->mu);
      pthread_mutex_unlock(&h->mu);
    }
    if (iris_atom_load_i64(&par_team.stopping))
      return NULL;
    seen = iris_atom_load_i64(&h->round);
    par_work();
    iris_handlers = NULL;
    mem_settle_counts();
  }
}

static void par_call(ParHelper *h) {
  pthread_mutex_lock(&h->mu);
  iris_atom_add_i64(&h->round, 1);
  pthread_cond_signal(&h->wake);
  pthread_mutex_unlock(&h->mu);
}

#if defined(__MINGW32__)
/* As `iris_async_shutdown`. */
static void par_team_shutdown(void) {
  win_park_late_threads();
  iris_atom_store_i64(&par_team.stopping, 1);
  ULONGLONG deadline = GetTickCount64() + (iris_program_ended ? 0 : 1000);
  for (int64_t i = 0; i < par_team.size; i++)
    par_call(&par_helpers[i]);
  for (int64_t i = 0; i < par_team.size; i++) {
    pthread_t thread = par_helpers[i].thread;
    if (pthread_equal(thread, pthread_self()))
      continue;
    ULONGLONG now = GetTickCount64();
    DWORD wait_ms = now < deadline ? (DWORD)(deadline - now) : 0;
    if (wait_ms < 100 && iris_atom_load_i64(&par_team.taken) == 0)
      wait_ms = 100; /* it only waits, and goes at once */
    HANDLE handle = (HANDLE)pthread_gethandle(thread);
    if (handle && WaitForSingleObject(handle, wait_ms) == WAIT_OBJECT_0)
      pthread_join(thread, NULL);
  }
}
#endif

/* The team is this thread's until `par_team.taken` is 0 again, if it has at
 * least `shares` threads. */
static int par_team_take(int64_t shares) {
  if (!iris_is_program || shares > PAR_MOST)
    return 0;
  pthread_mutex_lock(&par_team.mu);
  int mine = !par_team.taken && !par_team.stopping;
  if (mine) {
#if defined(__MINGW32__)
    if (par_team.size == 0)
      atexit(par_team_shutdown);
#endif
    while (par_team.size < shares) {
      ParHelper *h = &par_helpers[par_team.size];
      pthread_mutex_init(&h->mu, NULL);
      pthread_cond_init(&h->wake, NULL);
      if (pthread_create(&h->thread, NULL, par_helper,
                         (void *)(intptr_t)par_team.size) != 0)
        break;
#if !defined(__MINGW32__)
      pthread_detach(h->thread);
#endif
      par_team.size++;
    }
    mine = par_team.size >= shares;
    iris_atom_store_i64(&par_team.taken, mine);
  }
  pthread_mutex_unlock(&par_team.mu);
  return mine;
}

static int thread_has_tasks(void);

/* Whether a share of a loop may run on this thread: nothing that belongs to it
 * could get mixed up with what the loop does. */
static int par_may_join(void) {
  return !iris_active_ui_pool && !iris_tx_top && !iris_current_trap &&
         !g_tape_cleanup_hook && !thread_has_tasks();
}

/* The same without the team: in a library, or in a loop inside of another. */
typedef struct {
  void *(*work)(void *);
  char *args;
  size_t arg_size;
  int64_t next, shares;
} ParOwn;
static void *par_own_worker(void *loop) {
  ParOwn *own = (ParOwn *)loop;
  for (;;) {
    int64_t next = iris_atom_add_i64(&own->next, 1);
    if (next >= own->shares)
      return NULL;
    own->work(own->args + (size_t)next * own->arg_size);
  }
}

/* Runs `work` once for each of `shares` arguments, and comes back when all are
 * done. As many run at the same time as there are cores, this thread among them
 * if it may, and the first ones are started first. */
static void par_run(void *(*work)(void *), void *args, size_t arg_size,
                    int64_t shares) {
  static int64_t loops = 0; /* belongs to who has the team */
  int64_t threads = iris_hw_threads();
  if (threads > shares)
    threads = shares;
  int64_t helpers = threads - (threads > 1 && par_may_join());
  if (shares < 0x8000 && par_team_take(helpers)) {
    par_team.work = work;
    par_team.args = (char *)args;
    par_team.arg_size = arg_size;
    iris_atom_store_i64(&par_team.left, shares);
    loops = (loops + 1) & 0x7fffffff;
    iris_atom_store_i64(&par_team.claim, loops << 32 | shares << 16);
    for (int64_t w = 0; w < helpers; w++)
      par_call(&par_helpers[w]);
    if (helpers < threads) {
      IrisHandlerFrame *handlers = iris_handlers;
      par_work();
      iris_handlers = handlers;
    }
    for (int i = 0; i < PAR_AWAKE && iris_atom_load_i64(&par_team.left) > 0; i++)
      cpu_pause();
    pthread_mutex_lock(&par_team.mu);
    while (iris_atom_load_i64(&par_team.left) > 0)
      pthread_cond_wait(&par_team.done, &par_team.mu);
    iris_atom_store_i64(&par_team.taken, 0);
    pthread_mutex_unlock(&par_team.mu);
    return;
  }
  ParOwn own = {work, (char *)args, arg_size, 0, shares};
  pthread_t *started = xmalloc(sizeof(pthread_t) * (size_t)threads);
  /* Per-slot, not a high-water mark: a failed create in the middle would
   * otherwise leave an uninitialised handle inside the join range. */
  unsigned char *created = xmalloc((size_t)threads);
  for (int64_t w = 0; w < threads; w++) {
    created[w] = pthread_create(&started[w], NULL, par_own_worker, &own) == 0;
    if (!created[w])
      par_own_worker(&own); /* out of threads: here, rather than not at all */
  }
  for (int64_t w = 0; w < threads; w++) {
    if (created[w])
      pthread_join(started[w], NULL);
  }
  xfree(created);
  xfree(started);
}

/* Shares that stride the iteration space, not one thread per iteration.
 *
 * The previous implementation called pthread_create once per index, so
 * `par for i in 0..2000` created two thousand OS threads. At roughly 1 MB of
 * reserved stack each that is an address-space problem before it is a
 * performance one, and the creation cost so dominated that iterations barely
 * overlapped -- which was one of two accidents hiding the unsynchronised
 * collection mutation now fixed above.
 *
 * Striding rather than contiguous blocks keeps the split even when the body
 * cost varies with the index, which it usually does. */
void iris_par_for(void (*fn)(int64_t, void *), int64_t start, int64_t end,
                  void *arg) {
  int64_t n = end - start;
  if (n <= 0)
    return;

  int64_t workers = iris_hw_threads();
  if (workers > 1)
    workers *= PAR_CUT;
  if (workers > n)
    workers = n;
  if (workers <= 1) {
    for (int64_t i = start; i < end; i++)
      fn(i, arg);
    return;
  }
  iris_runtime_enable_mt();
  gc_begin_parallel_work();
  ParErrors errors;
  errors.caller = iris_current_trap;
  errors.failed = 0;
  errors.message[0] = '\0';
  pthread_mutex_init(&errors.mu, NULL);
  ParRangeArg *args = xmalloc(sizeof(ParRangeArg) * (size_t)workers);
  for (int64_t w = 0; w < workers; w++) {
    args[w].fn = fn;
    args[w].start = start + w;
    args[w].end = end;
    args[w].stride = workers;
    args[w].arg = arg;
    args[w].errors = &errors;
    args[w].handlers = iris_handlers;
  }
  par_run(par_for_range_worker, args, sizeof *args, workers);
  iris_atom_add_i64(&gc_parallel_work, -1);
  xfree(args);
  par_errors_raise(&errors);
}

/* `par for` whose body runs a contiguous range at a time, `fn(lo, hi, arg)`:
 * what a vectorised body needs, where `iris_par_for`'s strided split would
 * hand each thread every n-th index. One contiguous share per worker. */
typedef struct {
  void (*fn)(int64_t, int64_t, void *);
  int64_t lo, hi;
  void *arg;
  ParErrors *errors;
  IrisHandlerFrame *handlers;
} ParChunkArg;

static void *par_for_chunk_worker(void *p) {
  ParChunkArg *a = (ParChunkArg *)p;
  iris_handlers = a->handlers;
#if IRIS_ERROR_TRAPS
  IrisErrorTrap trap;
  if (a->errors && a->errors->caller) {
    iris_error_trap_push(&trap);
    if (IRIS_TRAP_SET(&trap)) {
      par_errors_note(a->errors, trap.message);
      return NULL;
    }
  }
#endif
  a->fn(a->lo, a->hi, a->arg);
#if IRIS_ERROR_TRAPS
  if (a->errors && a->errors->caller)
    iris_error_trap_pop(&trap);
#endif
  return NULL;
}

void iris_par_for_chunked(void (*fn)(int64_t, int64_t, void *), int64_t start,
                          int64_t end, void *arg) {
  int64_t n = end - start;
  if (n <= 0)
    return;

  int64_t workers = iris_hw_threads();
  if (workers > 1)
    workers *= PAR_CUT;
  if (workers > n)
    workers = n;
  if (workers <= 1) {
    fn(start, end, arg);
    return;
  }
  iris_runtime_enable_mt();
  gc_begin_parallel_work();
  ParErrors errors;
  errors.caller = iris_current_trap;
  errors.failed = 0;
  errors.message[0] = '\0';
  pthread_mutex_init(&errors.mu, NULL);
  ParChunkArg *args = xmalloc(sizeof(ParChunkArg) * (size_t)workers);
  int64_t share = n / workers, extra = n % workers, lo = start;
  for (int64_t w = 0; w < workers; w++) {
    int64_t len = share + (w < extra ? 1 : 0);
    args[w].fn = fn;
    args[w].lo = lo;
    args[w].hi = lo + len;
    args[w].arg = arg;
    args[w].errors = &errors;
    args[w].handlers = iris_handlers;
    lo += len;
  }
  par_run(par_for_chunk_worker, args, sizeof *args, workers);
  iris_atom_add_i64(&gc_parallel_work, -1);
  xfree(args);
  par_errors_raise(&errors);
}

typedef struct {
  IrisVal *(*invoke)(IrisVal *, IrisVal *);
  IrisVal *closure;
  IrisVal *arg;
  IrisVal *result;
  IrisHandlerFrame *handlers;
} ParMapArg;

static void *par_map_worker(void *arg) {
  ParMapArg *a = (ParMapArg *)arg;
  iris_handlers = a->handlers;
  a->result = a->invoke(a->closure, a->arg);
  return NULL;
}

IrisList *iris_par_map(IrisList *list, IrisVal *closure,
                       IrisVal *(*invoke)(IrisVal *, IrisVal *)) {
  int64_t n = iris_list_len(list);
  IrisList *results = iris_list_new();
  if (n <= 0)
    return results;
  iris_runtime_enable_mt();
  gc_begin_parallel_work();
  pthread_t *threads = xmalloc(sizeof(pthread_t) * (size_t)n);
  ParMapArg *args = xmalloc(sizeof(ParMapArg) * (size_t)n);
  unsigned char *created = xmalloc((size_t)n);
  for (int64_t i = 0; i < n; i++) {
    args[i].invoke = invoke;
    args[i].closure = closure;
    args[i].arg = iris_list_get(list, i);
    args[i].result = NULL;
    args[i].handlers = iris_handlers;
    if (pthread_create(&threads[i], NULL, par_map_worker, &args[i]) == 0) {
      created[i] = 1;
    } else {
      created[i] = 0;
      par_map_worker(&args[i]);
    }
  }
  for (int64_t i = 0; i < n; i++) {
    if (created[i])
      pthread_join(threads[i], NULL);
    iris_list_push(results, args[i].result);
  }
  iris_atom_add_i64(&gc_parallel_work, -1);
  xfree(created);
  xfree(threads);
  xfree(args);
  return results;
}
void iris_barrier(void) { /* no-op outside par_for; par_for already joins all */
}

// ── TaskGroup ──────────────────────────────────────────────────────────
typedef struct {
  IrisTaskGroup *group;
  void *(*fn)(void *);
  void *arg;
} IrisTaskGroupJob;

static IRIS_THREAD_LOCAL IrisTaskGroup *iris_current_task_group = NULL;

static void *iris_task_group_worker(void *raw) {
  IrisTaskGroupJob *job = (IrisTaskGroupJob *)raw;
  IrisTaskGroup *previous = iris_current_task_group;
  iris_current_task_group = job->group;
  job->fn(job->arg);
  iris_current_task_group = previous;

  pthread_mutex_lock(&job->group->mu);
  if (job->group->active > 0)
    job->group->active--;
  if (job->group->active == 0)
    pthread_cond_signal(&job->group->done);
  pthread_mutex_unlock(&job->group->mu);
  free(job);
  return NULL;
}

IrisTaskGroup *iris_task_group_new(void) {
  IrisUiPool *saved_pool = iris_active_ui_pool;
  iris_active_ui_pool = NULL;
  IrisTaskGroup *tg = xmalloc(sizeof(IrisTaskGroup));
  iris_active_ui_pool = saved_pool;
  tg->active = 0;
  tg->cancelled = 0;
  tg->closed = 0;
  pthread_mutex_init(&tg->mu, NULL);
  pthread_cond_init(&tg->done, NULL);
  return tg;
}
void iris_task_group_spawn(IrisTaskGroup *tg, void *fn, void *arg) {
  if (!tg || !fn)
    iris_panic("invalid task-group spawn");
  pthread_mutex_lock(&tg->mu);
  if (tg->closed) {
    pthread_mutex_unlock(&tg->mu);
    iris_panic("cannot spawn into a joined task group");
  }
  tg->active++;
  pthread_mutex_unlock(&tg->mu);

  IrisTaskGroupJob *job = (IrisTaskGroupJob *)malloc(sizeof(IrisTaskGroupJob));
  if (!job) {
    fprintf(stderr, "iris: out of memory\n");
    iris_fatal();
  }
  job->group = tg;
  job->fn = (void *(*)(void *))fn;
  job->arg = arg;
  iris_spawn_fn((void *)iris_task_group_worker, job);
}
void iris_task_group_join(IrisTaskGroup *tg) {
  if (!tg)
    return;
  if (iris_current_task_group == tg) {
    iris_panic("a task cannot join its own task group");
  }
  pthread_mutex_lock(&tg->mu);
  tg->closed = 1;
  while (tg->active > 0) {
    pthread_mutex_unlock(&tg->mu);
    /* As before a `recv`: a queued job may wait for something that this
     * thread does after the join, so another thread runs it. */
    if (!iris_async_keep_jobs_moving()) {
      pthread_mutex_lock(&tg->mu);
      if (tg->active > 0)
        pthread_cond_wait(&tg->done, &tg->mu);
      continue;
    }
    pthread_mutex_lock(&tg->mu);
  }
  pthread_mutex_unlock(&tg->mu);
}
void iris_task_group_cancel(IrisTaskGroup *tg) {
  if (!tg)
    return;
  pthread_mutex_lock(&tg->mu);
  tg->cancelled = 1;
  pthread_mutex_unlock(&tg->mu);
}
int32_t iris_task_group_is_cancelled(IrisTaskGroup *tg) {
  if (!tg)
    return 0;
  pthread_mutex_lock(&tg->mu);
  int32_t cancelled = tg->cancelled ? 1 : 0;
  pthread_mutex_unlock(&tg->mu);
  return cancelled;
}
int32_t iris_current_task_cancelled(void) {
  return iris_task_group_is_cancelled(iris_current_task_group);
}
int64_t iris_task_group_is_cancelled_i64(IrisTaskGroup *tg) {
  return (int64_t)iris_task_group_is_cancelled(tg);
}
int64_t iris_current_task_cancelled_i64(void) {
  return (int64_t)iris_current_task_cancelled();
}

// ---------------------------------------------------------------------------
// Effect handlers — thread-local handler stack with direct LLVM dispatch
// ---------------------------------------------------------------------------

#include <string.h>

#ifdef _MSC_VER
#define strdup _strdup
#endif

/* The frame `iris_push_handler_frame` will install: arms are added to it
 * first. */
static IRIS_THREAD_LOCAL IrisHandlerFrame *iris_next_handlers = NULL;

void iris_push_handler_arm(const char *effect_name, void *fn,
                           int32_t has_resume, IrisVal *closure) {
  IrisHandlerFrame *frame = iris_next_handlers;
  int64_t count = frame ? frame->count : 0;
  if (!frame || count == frame->capacity) {
    int64_t capacity = count ? count * 2 : 4;
    frame = (IrisHandlerFrame *)realloc(
        frame, sizeof(IrisHandlerFrame) +
                   (size_t)capacity * sizeof(IrisHandlerArm));
    if (!frame) {
      iris_panic("out of memory installing an effect handler");
      return;
    }
    frame->capacity = capacity;
    iris_next_handlers = frame;
  }
  IrisHandlerArm *arm = &frame->arms[count];
  arm->effect_name = effect_name;
  arm->fn = fn;
  arm->has_resume = has_resume;
  arm->closure = closure;
  if (closure)
    iris_retain(closure);
  frame->count = count + 1;
}

void iris_push_handler_frame(void) {
  IrisHandlerFrame *frame = iris_next_handlers;
  if (!frame)
    return;
  iris_next_handlers = NULL;
  frame->refs = 1;
  frame->outer = iris_handlers; /* takes over this thread's reference */
  iris_handlers = frame;
}

void iris_pop_handler(void) {
  if (iris_handlers)
    iris_handlers_set(iris_handlers->outer);
}

/* The innermost arm for `name`, and in `*from` the frame it is in. */
static IrisHandlerArm *find_handler_arm(const char *name,
                                        IrisHandlerFrame **from) {
  for (IrisHandlerFrame *f = iris_handlers; f; f = f->outer) {
    for (int64_t a = 0; a < f->count; a++) {
      if (strcmp(f->arms[a].effect_name, name) == 0) {
        if (from)
          *from = f;
        return &f->arms[a];
      }
    }
  }
  return NULL;
}

int32_t iris_can_handle(const char *name) {
  return find_handler_arm(name, NULL) != NULL ? 1 : 0;
}

int32_t iris_handler_has_resume(const char *name) {
  IrisHandlerArm *arm = find_handler_arm(name, NULL);
  return arm ? arm->has_resume : 0;
}

void iris_resume_cont(Continuation *cont, int64_t value) {
  if (cont == NULL)
    return;
  cont->filled = 1;
  cont->value = value;
}

int32_t iris_handler_depth(void) {
  int32_t depth = 0;
  for (IrisHandlerFrame *f = iris_handlers; f; f = f->outer)
    depth++;
  return depth;
}

void *iris_find_handler_fn(const char *name) {
  IrisHandlerArm *arm = find_handler_arm(name, NULL);
  return arm ? arm->fn : NULL;
}

void iris_unhandled_effect_abort(const char *effect_name) {
  char message[256];
  snprintf(message, sizeof message,
           "no handler for effect '%s' and no real implementation",
           effect_name ? effect_name : "(unknown)");
  iris_panic(message);
}

/* The function `name` of the C library, for an `extern def` that a handler
 * also intercepts: the program's own stub for it keeps the linker from
 * looking there. Stops the program when there is none. */
void *iris_extern_or_abort(const char *name) {
  void *found = NULL;
#if defined(_WIN32)
  static const char *const libraries[] = {"ucrtbase.dll", "msvcrt.dll"};
  for (int i = 0; i < 2 && !found; i++) {
    HMODULE library = GetModuleHandleA(libraries[i]);
    if (library)
      found = (void *)(uintptr_t)GetProcAddress(library, name);
  }
#elif !defined(__wasm__) && defined(RTLD_NEXT)
  found = dlsym(RTLD_NEXT, name);
#endif
  if (!found)
    iris_unhandled_effect_abort(name);
  return found;
}

/* Performs an operation some handler of the program names. Both functions
 * take the arguments as 64-bit carriers and give the result as one; the
 * compiler emits them, so each converts to its own types. */
int64_t iris_effect_dispatch_or_call(const char *effect_name,
                                     int64_t (*real_fn)(const int64_t *),
                                     Continuation *cont, const int64_t *args) {
  IrisHandlerFrame *from = NULL;
  IrisHandlerArm *arm = find_handler_arm(effect_name, &from);
  if (!arm)
    return real_fn(args);
  int64_t (*fn)(void *, const int64_t *, IrisVal *) =
      (int64_t (*)(void *, const int64_t *, IrisVal *))arm->fn;
  /* The arm runs outside the block it handles: an operation it performs
   * itself goes to the handlers around that block. */
  IrisHandlerFrame *inner = iris_handlers;
  iris_handlers = from->outer;
  iris_handlers_keep(iris_handlers);
  int64_t result = fn(cont, args, arm->closure);
  iris_handlers_drop(iris_handlers);
  iris_handlers = inner;
  /* Resumed: the operation gives the value the arm resumed with. */
  return cont && cont->filled ? cont->value : result;
}

// ---------------------------------------------------------------------------
// Atomics and mutexes
// ---------------------------------------------------------------------------

IrisAtomic *iris_atomic_new(IrisVal *initial) {
  IrisAtomic *a = xmalloc(sizeof(IrisAtomic));
  pthread_mutex_init(&a->mu, NULL);
  a->val = initial;
  a->number = 0;
  a->plain = 0;
  if (initial)
    iris_retain(initial);
  return a;
}
IrisAtomic *iris_atomic_new_i64(int64_t initial) {
  IrisAtomic *a = iris_atomic_new(NULL);
  a->number = initial;
  a->plain = 1;
  return a;
}
int64_t iris_atomic_load_i64(IrisAtomic *a) {
  if (a->plain)
    return atomic_number(a);
  IrisVal *v = iris_atomic_load(a);
  int64_t number = iris_unbox_i64(v);
  iris_drop_box(v);
  return number;
}
void iris_atomic_store_i64(IrisAtomic *a, int64_t val) {
  if (!a->plain) {
    iris_atomic_store(a, iris_box_i64(val));
    return;
  }
  iris_tx_record_atomic(a);
#if defined(_MSC_VER)
  iris_atom_store_i64(&a->number, val);
#else
  __atomic_store_n(&a->number, val, __ATOMIC_SEQ_CST);
#endif
}
int64_t iris_atomic_add_i64(IrisAtomic *a, int64_t by) {
  if (!a->plain) {
    IrisVal *boxed = iris_box_i64(by), *sum = iris_atomic_add(a, boxed);
    int64_t number = iris_unbox_i64(sum);
    iris_drop_box(boxed);
    iris_drop_box(sum);
    return number;
  }
  iris_tx_record_atomic(a);
  int64_t before = atomic_number(a);
  for (;;) {
    if ((by > 0 && before > INT64_MAX - by) ||
        (by < 0 && before < INT64_MIN - by))
      iris_overflow_abort(0, before, by);
#if defined(_MSC_VER)
    int64_t seen = _InterlockedCompareExchange64(
        (volatile LONG64 *)&a->number, before + by, before);
    if (seen == before)
      return before + by;
    before = seen;
#else
    if (__atomic_compare_exchange_n(&a->number, &before, before + by, 1,
                                    __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST))
      return before + by;
#endif
  }
}
IrisVal *iris_atomic_load(IrisAtomic *a) {
  if (a->plain)
    return iris_box_i64(atomic_number(a));
  pthread_mutex_lock(&a->mu);
  IrisVal *v = a->val;
  // A concurrent store can release the old box immediately after unlock.
  // Transfer a snapshot reference to the caller while it is still protected.
  if (v)
    iris_retain(v);
  pthread_mutex_unlock(&a->mu);
  return v;
}
void iris_atomic_store(IrisAtomic *a, IrisVal *val) {
  if (a->plain) {
    iris_atomic_store_i64(a, iris_unbox_i64(val));
    iris_retain(val); /* a box that nothing else holds goes with this */
    iris_release(val);
    return;
  }
  iris_tx_record_atomic(a);
  pthread_mutex_lock(&a->mu);
  if (val)
    iris_retain(val);
  if (a->val)
    iris_release(a->val);
  a->val = val;
  pthread_mutex_unlock(&a->mu);
}
/* The sum of two values of an integer type that is not 64 bits and signed;
 * -1 where it does not fit. */
static int int_sum(int64_t x, int64_t y, int32_t kind, int64_t *sum) {
  uint64_t bits = (uint64_t)x + (uint64_t)y;
  *sum = (int64_t)bits;
  if (kind == 5)
    return bits < (uint64_t)x ? -1 : 0;
  return *sum < int_kinds[kind].least ||
                 *sum > (int64_t)int_kinds[kind].greatest
             ? -1
             : 0;
}

/* `iris_atomic_add` where the type is one that a box does not say. */
IrisVal *iris_atomic_add_int(IrisAtomic *a, IrisVal *delta, int32_t kind) {
  iris_tx_record_atomic(a);
  pthread_mutex_lock(&a->mu);
  int64_t left = iris_unbox_i64(a->val), right = iris_unbox_i64(delta), sum;
  if (int_sum(left, right, kind, &sum) != 0) {
    pthread_mutex_unlock(&a->mu);
    iris_overflow_abort(kind == 5 ? 8 : 0, left, right);
  }
  IrisVal *replacement =
      kind == 5 ? iris_box_u64((uint64_t)sum) : iris_box_i64(sum);
  iris_retain(replacement);
  if (a->val)
    iris_release(a->val);
  a->val = replacement;
  pthread_mutex_unlock(&a->mu);
  return kind == 5 ? iris_box_u64((uint64_t)sum) : iris_box_i64(sum);
}

IrisVal *iris_atomic_add(IrisAtomic *a, IrisVal *delta) {
  if (a->plain)
    return iris_box_i64(iris_atomic_add_i64(a, iris_unbox_i64(delta)));
  iris_tx_record_atomic(a);
  pthread_mutex_lock(&a->mu);
  IrisVal *result = iris_alloc_val(IRIS_TAG_I64);
  IrisVal *replacement = NULL;
  if (a->val && a->val->tag == IRIS_TAG_I64 && delta &&
      delta->tag == IRIS_TAG_I64) {
    int64_t left = a->val->i64, right = delta->i64;
    if ((right > 0 && left > INT64_MAX - right) ||
        (right < 0 && left < INT64_MIN - right)) {
      pthread_mutex_unlock(&a->mu);
      iris_overflow_abort(0, left, right);
      iris_fatal();
    }
    replacement = iris_box_i64(left + right);
    result->i64 = replacement->i64;
  } else if (a->val && a->val->tag == IRIS_TAG_I32 && delta &&
             delta->tag == IRIS_TAG_I32) {
    int64_t sum = (int64_t)a->val->i32 + delta->i32;
    if (sum < INT32_MIN || sum > INT32_MAX) {
      int32_t left = a->val->i32, right = delta->i32;
      pthread_mutex_unlock(&a->mu);
      iris_overflow_abort(0, left, right);
      iris_fatal();
    }
    replacement = iris_box_i32((int32_t)sum);
    result->tag = IRIS_TAG_I32;
    result->i32 = (int32_t)sum;
  } else if (a->val && a->val->tag == IRIS_TAG_F32) {
    /* Rounded to an `f32` each time, as `+` does. */
    float d = (float)(iris_unbox_f64(a->val) + iris_unbox_f64(delta));
    replacement = iris_box_f32(d);
    result->tag = IRIS_TAG_F32;
    result->f32 = d;
  } else if (a->val && a->val->tag == IRIS_TAG_F64) {
    double d = iris_unbox_f64(a->val) + iris_unbox_f64(delta);
    replacement = iris_box_f64(d);
    result->tag = IRIS_TAG_F64;
    result->f64 = d;
  } else {
    result->tag = IRIS_TAG_I64;
    result->i64 = 0;
  }
  if (replacement) {
    iris_retain(replacement);
    if (a->val)
      iris_release(a->val);
    a->val = replacement;
  }
  pthread_mutex_unlock(&a->mu);
  return result;
}
IrisMutex *iris_mutex_new(IrisVal *initial) {
  IrisMutex *m = xmalloc(sizeof(IrisMutex));
  pthread_mutex_init(&m->mu, NULL);
  m->val = initial;
  if (initial)
    iris_retain(initial);
  return m;
}
IrisVal *iris_mutex_lock(IrisMutex *m) {
  pthread_mutex_lock(&m->mu);
  return m->val;
}
void iris_mutex_unlock(IrisMutex *m) { pthread_mutex_unlock(&m->mu); }

// ---------------------------------------------------------------------------
// Grad (forward-mode autodiff — dual numbers)
// ---------------------------------------------------------------------------

IrisGrad *iris_make_grad(double value, double tangent) {
  IrisGrad *g = xmalloc(sizeof(IrisGrad));
  g->value = value;
  g->tangent = tangent;
  return g;
}
double iris_grad_value(IrisGrad *g) { return g ? g->value : 0.0; }
double iris_grad_tangent(IrisGrad *g) { return g ? g->tangent : 0.0; }

IrisGrad *iris_grad_add(IrisGrad *a, IrisGrad *b) {
  double av = a ? a->value : 0.0, at = a ? a->tangent : 0.0;
  double bv = b ? b->value : 0.0, bt = b ? b->tangent : 0.0;
  return iris_make_grad(av + bv, at + bt);
}

IrisGrad *iris_grad_sub(IrisGrad *a, IrisGrad *b) {
  double av = a ? a->value : 0.0, at = a ? a->tangent : 0.0;
  double bv = b ? b->value : 0.0, bt = b ? b->tangent : 0.0;
  return iris_make_grad(av - bv, at - bt);
}

IrisGrad *iris_grad_mul(IrisGrad *a, IrisGrad *b) {
  double av = a ? a->value : 0.0, at = a ? a->tangent : 0.0;
  double bv = b ? b->value : 0.0, bt = b ? b->tangent : 0.0;
  return iris_make_grad(av * bv, av * bt + at * bv);
}

IrisGrad *iris_grad_div(IrisGrad *a, IrisGrad *b) {
  double av = a ? a->value : 0.0, at = a ? a->tangent : 0.0;
  double bv = b ? b->value : 0.0, bt = b ? b->tangent : 0.0;
  return iris_make_grad(av / bv, (at * bv - av * bt) / (bv * bv));
}

IrisGrad *iris_grad_neg(IrisGrad *a) {
  double av = a ? a->value : 0.0, at = a ? a->tangent : 0.0;
  return iris_make_grad(-av, -at);
}

// ---------------------------------------------------------------------------
// Sparse lists: the numbers of a list that are not zero, with their places
// ---------------------------------------------------------------------------

/* A sparse value owns its numbers. It held the list's own boxes once, which
 * went with the list. */
static IrisSparse *sparse_new(size_t size, IrisTag tag) {
  IrisSparse *sp = xcalloc(1, sizeof(IrisSparse));
  sp->cap = 8;
  sp->indices = xmalloc(sizeof(size_t) * sp->cap);
  sp->values = xmalloc(sizeof(IrisVal *) * sp->cap);
  sp->size = size;
  sp->tag = tag;
  return sp;
}

static IrisVal *number_box(const IrisVal *v) {
  switch (v->tag) {
  case IRIS_TAG_I32:
    return iris_box_i32(v->i32);
  case IRIS_TAG_F64:
    return iris_box_f64(v->f64);
  case IRIS_TAG_F32:
    return iris_box_f32(v->f32);
  default:
    return iris_box_i64(v->i64);
  }
}

static double number_as_f64(const IrisVal *v) {
  switch (v->tag) {
  case IRIS_TAG_I32:
    return (double)v->i32;
  case IRIS_TAG_F64:
    return v->f64;
  case IRIS_TAG_F32:
    return (double)v->f32;
  default:
    return (double)v->i64;
  }
}

/* Adds the number at `index`, behind those already there; a zero is left out. */
static void sparse_put(IrisSparse *sp, size_t index, const IrisVal *v) {
  if (number_as_f64(v) == 0.0)
    return;
  if (sp->len == sp->cap) {
    sp->cap *= 2;
    sp->indices = xrealloc(sp->indices, sizeof(size_t) * sp->cap);
    sp->values = xrealloc(sp->values, sizeof(IrisVal *) * sp->cap);
  }
  IrisVal *own = number_box(v);
  iris_retain(own);
  sp->indices[sp->len] = index;
  sp->values[sp->len] = own;
  sp->len++;
}

IrisSparse *iris_sparsify(IrisList *dense) {
  size_t size = dense ? dense->len : 0;
  IrisTag tag = IRIS_TAG_I64;
  if (dense && dense->elem_kind == 2)
    tag = IRIS_TAG_F64;
  else if (size > 0 && dense->elem_kind == 0 && dense->data[0])
    tag = dense->data[0]->tag;
  IrisSparse *sp = sparse_new(size, tag);
  for (size_t i = 0; i < size; i++) {
    IrisVal raw;
    memset(&raw, 0, sizeof(raw));
    raw.tag = tag;
    if (dense->elem_kind == 1)
      raw.i64 = ((const int64_t *)dense->raw_data)[i];
    else if (dense->elem_kind == 2)
      raw.f64 = ((const double *)dense->raw_data)[i];
    else if (dense->elem_kind == 3)
      raw.i64 = ((const uint8_t *)dense->raw_data)[i];
    else if (dense->data[i])
      raw = *dense->data[i];
    sparse_put(sp, i, &raw);
  }
  return sp;
}

IrisSparse *iris_tensor_sparsify(IrisTensor *t) {
  IrisSparse *sp = sparse_new(t ? (size_t)t->numel : 0, IRIS_TAG_F32);
  for (size_t i = 0; i < sp->size; i++) {
    IrisVal v;
    memset(&v, 0, sizeof(v));
    v.tag = IRIS_TAG_F32;
    v.f32 = t->data[i];
    sparse_put(sp, i, &v);
  }
  return sp;
}

/* The whole list again, as long as it was. */
IrisList *iris_densify(IrisSparse *sp) {
  IrisList *l = iris_list_new();
  if (!sp)
    return l;
  IrisVal zero;
  memset(&zero, 0, sizeof(zero));
  zero.tag = sp->tag;
  size_t at = 0;
  for (size_t i = 0; i < sp->size; i++) {
    int here = at < sp->len && sp->indices[at] == i;
    iris_list_push(l, number_box(here ? sp->values[at++] : &zero));
  }
  return l;
}

int64_t iris_sparse_nnz(IrisSparse *sp) { return sp ? (int64_t)sp->len : 0; }

/* `a + b`, `a - b` or `a * b` (`op` 0, 1 or 2) of two numbers of one type,
 * checked as the operators on numbers are. */
static IrisVal number_op(int32_t op, const IrisVal *a, const IrisVal *b) {
  IrisVal r;
  memset(&r, 0, sizeof(r));
  r.tag = a->tag;
  switch (a->tag) {
  case IRIS_TAG_F64:
    r.f64 = op == 0 ? a->f64 + b->f64
                    : op == 1 ? a->f64 - b->f64 : a->f64 * b->f64;
    break;
  case IRIS_TAG_F32:
    r.f32 = op == 0 ? a->f32 + b->f32
                    : op == 1 ? a->f32 - b->f32 : a->f32 * b->f32;
    break;
  case IRIS_TAG_I32: {
    int64_t x = a->i32, y = b->i32;
    int64_t wide = op == 0 ? x + y : op == 1 ? x - y : x * y;
    if (wide < INT32_MIN || wide > INT32_MAX) {
      iris_overflow_abort(op, x, y);
      iris_fatal();
    }
    r.i32 = (int32_t)wide;
    break;
  }
  default: {
    int64_t x = a->i64, y = b->i64;
    int over;
    if (op == 0) {
      over = (y > 0 && x > INT64_MAX - y) || (y < 0 && x < INT64_MIN - y);
    } else if (op == 1) {
      over = (y < 0 && x > INT64_MAX + y) || (y > 0 && x < INT64_MIN + y);
    } else if (x == 0 || y == 0) {
      over = 0;
    } else if (x == -1 || y == -1) {
      over = (x == -1 ? y : x) == INT64_MIN;
    } else {
      over = x > 0 ? (y > 0 ? x > INT64_MAX / y : y < INT64_MIN / x)
                   : (y > 0 ? x < INT64_MIN / y : x < INT64_MAX / y);
    }
    if (over) {
      iris_overflow_abort(op, x, y);
      iris_fatal();
    }
    r.i64 = op == 0 ? x + y : op == 1 ? x - y : x * y;
    break;
  }
  }
  return r;
}

static IrisSparse *sparse_merge(int32_t op, IrisSparse *a, IrisSparse *b) {
  size_t size = a->size > b->size ? a->size : b->size;
  IrisSparse *sp = sparse_new(size, a->tag);
  IrisVal zero;
  memset(&zero, 0, sizeof(zero));
  zero.tag = a->tag;
  size_t i = 0, j = 0;
  while (i < a->len || j < b->len) {
    size_t at = i < a->len ? a->indices[i] : b->indices[j];
    if (j < b->len && b->indices[j] < at)
      at = b->indices[j];
    const IrisVal *x = i < a->len && a->indices[i] == at ? a->values[i++] : &zero;
    const IrisVal *y = j < b->len && b->indices[j] == at ? b->values[j++] : &zero;
    IrisVal r = number_op(op, x, y);
    sparse_put(sp, at, &r);
  }
  return sp;
}

IrisSparse *iris_sparse_add(IrisSparse *a, IrisSparse *b) {
  return sparse_merge(0, a, b);
}

IrisSparse *iris_sparse_sub(IrisSparse *a, IrisSparse *b) {
  return sparse_merge(1, a, b);
}

static IrisSparse *sparse_scale(IrisSparse *a, const IrisVal *by) {
  IrisSparse *sp = sparse_new(a->size, a->tag);
  for (size_t i = 0; i < a->len; i++) {
    IrisVal r = number_op(2, a->values[i], by);
    sparse_put(sp, a->indices[i], &r);
  }
  return sp;
}

/* A sparse list of floats times a number. */
IrisSparse *iris_sparse_mul_scalar(IrisSparse *a, double s) {
  IrisVal by;
  memset(&by, 0, sizeof(by));
  by.tag = a->tag;
  if (a->tag == IRIS_TAG_F32)
    by.f32 = (float)s;
  else
    by.f64 = s;
  return sparse_scale(a, &by);
}

/* A sparse list of whole numbers times one. */
IrisSparse *iris_sparse_mul_int(IrisSparse *a, int64_t s) {
  IrisVal by;
  memset(&by, 0, sizeof(by));
  by.tag = a->tag;
  if (a->tag == IRIS_TAG_I32)
    by.i32 = (int32_t)s;
  else
    by.i64 = s;
  return sparse_scale(a, &by);
}

// ---------------------------------------------------------------------------
// Reverse-mode AD runtime
// ---------------------------------------------------------------------------
// The tape was a *fixed thread-local array* of 131,072 nodes, plus
// a topological buffer of the same length. At 88 bytes a node that is 11.5 MB +
// 1 MB reserved per thread, whether or not the thread ever called `grad`:
//
//   $ size -A iris_runtime.o
//   .tls$    12747312        <- 12.7 MB, against 86896 bytes of .text
//
// Measured at 77.4 MB for 4 threads and 808.1 MB for 64 -- ~12.2 MB per thread
// of committed working set, for threads that only slept and sent an integer.
// It also put a 12.7 MB TLS template in every binary IRIS produced. See
// known-issues #47.
//
// Now allocated lazily, in chunks: growing copies nothing, and a node stays
// where it is while a pass walks the graph.
//
// The ceiling was 32 chunks (131,072 nodes). A graph larger than that wrapped
// onto its own earlier nodes before backward ran, and a thread that made more
// leaves than that got zero gradients, both without an error (known-issues
// #173). It is now 8,192 chunks (33,554,432 nodes, 3 GB) per region, still
// allocated only when used, and both limits fail loudly: see
// iris_tape_new_node and iris_tape_collect_topo.
#define IRIS_TAPE_CHUNK_NODES 4096
#if UINTPTR_MAX > 0xFFFFFFFFu
#define IRIS_TAPE_MAX_CHUNKS 8192
#define IRIS_TAPE_SLOT_BITS 26
#else
#define IRIS_TAPE_MAX_CHUNKS 128
#define IRIS_TAPE_SLOT_BITS 20
#endif
#define IRIS_TAPE_REGION_NODES (IRIS_TAPE_CHUNK_NODES * IRIS_TAPE_MAX_CHUNKS)

// What compiled code holds for a taped value: the slot of its node, one bit
// for the region it is in, and which use of the slot it is (its generation).
// It was the node's address, and slots are used again: a value from before a
// `backward` silently read whatever had taken its slot (known-issues #263).
// 0 is "a plain number".
typedef uintptr_t IrisTapeHandle;
#define IRIS_TAPE_SLOT_MASK (((uintptr_t)1 << IRIS_TAPE_SLOT_BITS) - 1)
#define IRIS_TAPE_LEAF_BIT ((uintptr_t)1 << IRIS_TAPE_SLOT_BITS)
#define IRIS_TAPE_GEN_SHIFT (IRIS_TAPE_SLOT_BITS + 1)

typedef struct {
  // This node, as compiled code knows it. A handle that differs was given out
  // for an earlier use of the slot.
  IrisTapeHandle handle;
  double primal;
  double grad;
  const char *op;
  IrisTapeHandle parents[2];
  double parent_primals[2];
  int64_t parent_count;
  uint64_t grad_epoch;
  uint64_t visit_epoch;
} IrisTapeNode;

typedef struct {
  IrisTapeNode **data;
  size_t len;
  size_t cap;
} IrisTapeVec;

// The nodes of one kind that this thread has made: `len` of them are in use.
//
// `tape(..)` values (leaves) and what is computed from them are apart, as they
// are let go at different times: a training loop that tapes its weights once
// needs the leaves for as long as it runs, and the rest only until the next
// `backward`. A function gives back what it used (iris_tape_release), and so
// does a `backward` or a `tape(..)` when nothing after it needs what is there
// (src/codegen/tape_regions.rs decides that): this is what keeps a training
// loop from growing without bound.
typedef struct {
  IrisTapeNode **chunks; // room for chunk_cap of them
  size_t chunk_count;
  size_t chunk_cap;
  size_t len;
  // Nodes below this are kept: see iris_tape_pin.
  size_t pinned;
  uint64_t gen;
} IrisTapeRegion;

// [0] holds what is computed, [1] the leaves. The chunks are allocated when
// used.
static IRIS_THREAD_LOCAL IrisTapeRegion iris_tape_regions[2];
static IRIS_THREAD_LOCAL IrisTapeNode **iris_topo_buffer = NULL;
static IRIS_THREAD_LOCAL size_t iris_topo_buffer_cap = 0;
// Work stack for the walk in iris_tape_collect_topo, kept like the buffer above.
static IRIS_THREAD_LOCAL uintptr_t *iris_topo_stack = NULL;
static IRIS_THREAD_LOCAL size_t iris_topo_stack_cap = 0;

static IRIS_THREAD_LOCAL uint64_t iris_tape_grad_epoch = 0;
static IRIS_THREAD_LOCAL uint64_t iris_tape_visit_epoch = 0;

// Releases this thread's tape. Called from a TLS destructor on thread exit and
// from iris_runtime_cleanup for the main thread.
static void iris_tape_thread_free(void) {
  for (int r = 0; r < 2; r++) {
    IrisTapeRegion *region = &iris_tape_regions[r];
    for (size_t i = 0; i < region->chunk_count; i++) {
      free(region->chunks[i]);
    }
    free(region->chunks);
    region->chunks = NULL;
    region->chunk_count = 0;
    region->chunk_cap = 0;
    region->len = 0;
    region->pinned = 0;
  }
  free(iris_topo_buffer);
  iris_topo_buffer = NULL;
  iris_topo_buffer_cap = 0;
  free(iris_topo_stack);
  iris_topo_stack = NULL;
  iris_topo_stack_cap = 0;
}

// Without this, a thread that used autodiff would leak its chunks on exit --
// which the old fixed array never had to worry about, because it was never
// allocated. `spawn` calls the user function directly (no wrapper to free
// from), and par_for workers are separate threads again, so a TLS destructor is
// the one hook that covers every thread the runtime creates.
#if !defined(_MSC_VER) && !defined(__wasm__)
static pthread_key_t iris_tape_tls_key;
static pthread_once_t iris_tape_tls_once = PTHREAD_ONCE_INIT;
static int iris_tape_key_made = 0;

static void iris_tape_tls_dtor(void *unused) {
  (void)unused;
  // Runs on the exiting thread, so the thread-local pointers are still ours.
  iris_tape_thread_free();
}
static void iris_tape_tls_init(void) {
  iris_tape_key_made =
      pthread_key_create(&iris_tape_tls_key, iris_tape_tls_dtor) == 0;
}

#if !defined(__wasm__) && !defined(_MSC_VER)
/* A library may be unloaded before the threads end that have used it. What they
 * would call at their end is gone then. */
__attribute__((destructor)) static void library_unloaded(void) {
  if (iris_is_program)
    return;
#if IRIS_THREAD_MEM
  if (iris_mem_key_made)
    pthread_key_delete(iris_mem_key);
#endif
  if (iris_tape_key_made)
    pthread_key_delete(iris_tape_tls_key);
}
#endif
static void iris_tape_tls_arm(void) {
  pthread_once(&iris_tape_tls_once, iris_tape_tls_init);
  // The value is a sentinel; the destructor reads the thread-locals directly.
  // It must be non-NULL or the destructor is not run.
  if (!pthread_getspecific(iris_tape_tls_key)) {
    pthread_setspecific(iris_tape_tls_key, (void *)1);
  }
}
#else
static void iris_tape_tls_arm(void) {}
#endif

static IrisTapeNode *iris_tape_slot(const IrisTapeRegion *region, size_t at) {
  return &region->chunks[at / IRIS_TAPE_CHUNK_NODES][at % IRIS_TAPE_CHUNK_NODES];
}

// The node `handle` stands for; NULL for a plain number, and for a node whose
// slot has been used again since.
static IrisTapeNode *iris_tape_node(IrisTapeHandle handle) {
  size_t slot = (size_t)(handle & IRIS_TAPE_SLOT_MASK);
  const IrisTapeRegion *region =
      &iris_tape_regions[(handle & IRIS_TAPE_LEAF_BIT) != 0];
  if (slot == 0 || slot > region->chunk_count * IRIS_TAPE_CHUNK_NODES)
    return NULL;
  IrisTapeNode *node = iris_tape_slot(region, slot - 1);
  return node->handle == handle ? node : NULL;
}

// How many nodes a region may hold. IRIS_TAPE_NODES sets a lower limit, for a
// program that should stop before it takes gigabytes.
static size_t iris_tape_limit(void) {
  static int64_t limit = 0;
  int64_t known = iris_atom_load_i64(&limit);
  if (!known) {
    const char *asked = getenv("IRIS_TAPE_NODES");
    long long n = asked ? strtoll(asked, NULL, 10) : 0;
    known = n > 0 && n < IRIS_TAPE_REGION_NODES ? (int64_t)n
                                                : (int64_t)IRIS_TAPE_REGION_NODES;
    iris_atom_store_i64(&limit, known);
  }
  return (size_t)known;
}

// The next free node of a region, with its handle set.
static IrisTapeNode *iris_tape_new_node(int is_leaf) {
  IrisTapeRegion *region = &iris_tape_regions[is_leaf];
  if (region->len >= iris_tape_limit()) {
    // What is computed starts again from the first slot, so that a loop that
    // records without ever calling backward stays bounded; a graph that needs
    // a node lost this way is reported. Leaves must not: their gradients are
    // read after the pass. Running out of them used to give a gradient of zero
    // with no error (#173).
    if (is_leaf)
      iris_runtime_error(
          "E0405",
          "autodiff: more than %d values were made with tape(...) on this "
          "thread; each is kept so its gradient can be read",
          (int)iris_tape_limit());
    region->len = 0;
    region->pinned = 0;
    region->gen++;
  }
  size_t chunk = region->len / IRIS_TAPE_CHUNK_NODES;
  if (chunk >= region->chunk_count) {
    // Slots are taken in order, so this is always the next chunk.
    if (chunk == region->chunk_cap) {
      size_t cap = chunk ? chunk * 2 : 8;
      IrisTapeNode **grown = (IrisTapeNode **)realloc(
          region->chunks, cap * sizeof(IrisTapeNode *));
      if (!grown)
        iris_runtime_error("E0405", "autodiff: out of memory for the tape");
      region->chunks = grown;
      region->chunk_cap = cap;
    }
    IrisTapeNode *made =
        (IrisTapeNode *)calloc(IRIS_TAPE_CHUNK_NODES, sizeof(IrisTapeNode));
    if (!made)
      iris_runtime_error("E0405", "autodiff: out of memory for the tape");
    g_tape_cleanup_hook = iris_tape_thread_free;
    iris_tape_tls_arm();
    region->chunks[chunk] = made;
    region->chunk_count = chunk + 1;
  }
  IrisTapeNode *node = iris_tape_slot(region, region->len);
  region->len++;
  node->handle = ((uintptr_t)region->gen << IRIS_TAPE_GEN_SHIFT) |
                 (is_leaf ? IRIS_TAPE_LEAF_BIT : 0) | (uintptr_t)region->len;
  return node;
}

// How much of a region is in use: what a function that records reads when it
// starts, to give back what it added.
int64_t iris_tape_mark(int64_t leaves) {
  return (int64_t)iris_tape_regions[leaves != 0].len;
}

// Everything a region got since `mark` was read may be used again.
void iris_tape_release(int64_t leaves, int64_t mark) {
  IrisTapeRegion *region = &iris_tape_regions[leaves != 0];
  size_t to = (size_t)mark > region->pinned ? (size_t)mark : region->pinned;
  if (region->len == to)
    return;
  region->len = to;
  region->gen++;
}

// An async function waits with handles to nodes: what is there now stays, also
// when a function that was running before it gives back what it used.
void iris_tape_pin(void) {
  for (int r = 0; r < 2; r++)
    iris_tape_regions[r].pinned = iris_tape_regions[r].len;
}

static uint64_t iris_tape_next_epoch(uint64_t *epoch) {
  (*epoch)++;
  if (*epoch == 0)
    (*epoch)++;
  return *epoch;
}

static void iris_tape_vec_push(IrisTapeVec *vec, IrisTapeNode *node) {
  if (vec->len < vec->cap) {
    vec->data[vec->len++] = node;
  }
}

static int iris_topo_stack_push(size_t *len, uintptr_t entry) {
  if (*len == iris_topo_stack_cap) {
    size_t cap = iris_topo_stack_cap ? iris_topo_stack_cap * 2 : 256;
    uintptr_t *grown =
        (uintptr_t *)realloc(iris_topo_stack, cap * sizeof(uintptr_t));
    if (!grown)
      return 0;
    iris_tape_tls_arm();
    iris_topo_stack = grown;
    iris_topo_stack_cap = cap;
  }
  iris_topo_stack[(*len)++] = entry;
  return 1;
}

// Every node `node` depends on, each once, each after its parents. A loop with
// its own stack, not recursion: a training loop of many steps makes a chain as
// long as the loop, and recursing along it overflowed the thread's stack
// (known-issues #173). An entry with the low bit set means "the parents are
// done, emit the node"; nodes come from calloc'd chunks, so the bit is free.
// Returns 0 when the work stack cannot grow; the order is then incomplete.
static int iris_tape_collect_topo(IrisTapeNode *node, uint64_t visit_epoch,
                                  IrisTapeVec *topo) {
  size_t len = 0;
  if (!iris_topo_stack_push(&len, (uintptr_t)node))
    return 0;
  while (len > 0) {
    uintptr_t entry = iris_topo_stack[--len];
    IrisTapeNode *cur = (IrisTapeNode *)(entry & ~(uintptr_t)1);
    if (entry & 1) {
      iris_tape_vec_push(topo, cur);
      continue;
    }
    if (cur->visit_epoch == visit_epoch)
      continue;
    cur->visit_epoch = visit_epoch;
    if (!iris_topo_stack_push(&len, entry | 1))
      return 0;
    // Pushed last-first so parents[0] is walked first, as before.
    for (int64_t i = cur->parent_count; i > 0; i--) {
      if (cur->parents[i - 1] == 0)
        continue;
      IrisTapeNode *parent = iris_tape_node(cur->parents[i - 1]);
      if (!parent)
        iris_runtime_error(
            "E0405",
            "autodiff: part of this graph was overwritten before backward "
            "reached it; more than %d operations were recorded since it was "
            "made",
            (int)iris_tape_limit());
      if (!iris_topo_stack_push(&len, (uintptr_t)parent))
        return 0;
    }
  }
  return 1;
}

static void iris_tape_accumulate(IrisTapeHandle to, double delta) {
  IrisTapeNode *parent = to ? iris_tape_node(to) : NULL;
  if (parent)
    parent->grad += delta;
}

void *iris_tape_record(double value, const char *op, int64_t parent_count,
                       void *const *parents, const double *parent_primals) {
  // A leaf is recorded with op "leaf" (src/lower/taped.rs).
  int is_leaf = (op && strcmp(op, "leaf") == 0);
  IrisTapeNode *node = iris_tape_new_node(is_leaf);
  node->primal = value;
  node->op = op ? op : "";
  node->parent_count =
      parent_count > 0 ? (parent_count > 2 ? 2 : parent_count) : 0;
  node->grad = 0.0;
  node->grad_epoch = 0;
  node->visit_epoch = 0;
  for (int64_t i = 0; i < node->parent_count; i++) {
    node->parents[i] = parents ? (IrisTapeHandle)parents[i] : 0;
    const IrisTapeNode *parent = iris_tape_node(node->parents[i]);
    node->parent_primals[i] = parent           ? parent->primal
                              : parent_primals ? parent_primals[i]
                                               : 0.0;
  }
  return (void *)node->handle;
}

void iris_backward(void *loss) {
  IrisTapeNode *loss_node = iris_tape_node((IrisTapeHandle)loss);
  if (!loss_node)
    iris_runtime_error(
        "E0405",
        "autodiff: the value backward was called on is no longer recorded; "
        "more than %d operations were recorded since it was made",
        (int)iris_tape_limit());

  // Size the topological buffer to the tape actually in use, not to the
  // ceiling. A thread that recorded 300 nodes needs one chunk's worth, not
  // 1 MB.
  size_t needed =
      (iris_tape_regions[0].chunk_count + iris_tape_regions[1].chunk_count) *
      IRIS_TAPE_CHUNK_NODES;
  if (iris_topo_buffer_cap < needed) {
    IrisTapeNode **grown = (IrisTapeNode **)realloc(
        iris_topo_buffer, needed * sizeof(IrisTapeNode *));
    if (!grown)
      iris_runtime_error("E0405", "autodiff: out of memory for backward");
    iris_tape_tls_arm();
    iris_topo_buffer = grown;
    iris_topo_buffer_cap = needed;
  }

  IrisTapeVec topo;
  topo.data = iris_topo_buffer;
  topo.len = 0;
  topo.cap = iris_topo_buffer_cap;

  uint64_t visit_epoch = iris_tape_next_epoch(&iris_tape_visit_epoch);
  uint64_t grad_epoch = iris_tape_next_epoch(&iris_tape_grad_epoch);

  if (!iris_tape_collect_topo(loss_node, visit_epoch, &topo))
    iris_runtime_error("E0405", "autodiff: out of memory for backward");
  for (size_t i = 0; i < topo.len; i++) {
    topo.data[i]->grad = 0.0;
    topo.data[i]->grad_epoch = grad_epoch;
  }
  loss_node->grad = 1.0;

  for (size_t i = topo.len; i > 0; i--) {
    const IrisTapeNode *node = topo.data[i - 1];
    const char *op = node->op;
    IrisTapeHandle a = node->parents[0], b = node->parents[1];
    double x = node->parent_primals[0], y = node->parent_primals[1];
    double grad = node->grad;
    if (node->parent_count == 0)
      continue;

    if (strcmp(op, "add") == 0) {
      iris_tape_accumulate(a, grad);
      if (node->parent_count >= 2)
        iris_tape_accumulate(b, grad);
    } else if (strcmp(op, "sub") == 0) {
      iris_tape_accumulate(a, grad);
      if (node->parent_count >= 2)
        iris_tape_accumulate(b, -grad);
    } else if (strcmp(op, "mul") == 0) {
      iris_tape_accumulate(a, grad * y);
      iris_tape_accumulate(b, grad * x);
    } else if (strcmp(op, "div") == 0) {
      iris_tape_accumulate(a, grad / y);
      iris_tape_accumulate(b, -grad * x / (y * y));
    } else if (strcmp(op, "neg") == 0) {
      iris_tape_accumulate(a, -grad);
    } else if (strcmp(op, "sin") == 0) {
      iris_tape_accumulate(a, grad * cos(x));
    } else if (strcmp(op, "cos") == 0) {
      iris_tape_accumulate(a, -grad * sin(x));
    } else if (strcmp(op, "exp") == 0) {
      iris_tape_accumulate(a, grad * exp(x));
    } else if (strcmp(op, "log") == 0) {
      iris_tape_accumulate(a, grad / x);
    } else if (strcmp(op, "sqrt") == 0) {
      iris_tape_accumulate(a, grad / (2.0 * sqrt(x)));
    } else if (strcmp(op, "relu") == 0) {
      iris_tape_accumulate(a, x > 0.0 ? grad : 0.0);
    } else if (strcmp(op, "sigmoid") == 0) {
      double s = 1.0 / (1.0 + exp(-x));
      iris_tape_accumulate(a, grad * s * (1.0 - s));
    } else if (strcmp(op, "tanh") == 0) {
      double t = tanh(x);
      iris_tape_accumulate(a, grad * (1.0 - t * t));
    } else if (strcmp(op, "pow") == 0) {
      if (a)
        iris_tape_accumulate(a, grad * y * pow(x, y - 1.0));
      if (b)
        iris_tape_accumulate(b, grad * pow(x, y) * log(x));
    } else if (strcmp(op, "abs") == 0) {
      iris_tape_accumulate(a, grad * (x >= 0.0 ? 1.0 : -1.0));
    }
  }
}

double iris_tape_grad(void *handle) {
  const IrisTapeNode *node = iris_tape_node((IrisTapeHandle)handle);
  if (!node)
    iris_runtime_error(
        "E0405",
        "autodiff: the value whose gradient is read is no longer recorded; "
        "more than %d operations were recorded since it was made",
        (int)iris_tape_limit());
  return node->grad_epoch == iris_tape_grad_epoch ? node->grad : 0.0;
}

// ---------------------------------------------------------------------------
// Non-scalar array fallback (for complex / mixed-type arrays)
// ---------------------------------------------------------------------------

IrisList *iris_alloc_array(void) { return iris_list_new(); }
IrisVal *iris_array_load(IrisList *arr, int64_t idx) {
  return iris_list_get(arr, idx);
}
void iris_array_store(IrisList *arr, int64_t idx, IrisVal *val) {
  iris_list_set(arr, idx, val);
}

// ---------------------------------------------------------------------------
// Tensor ops — real compute (replacing shape-tracking stubs)
// ---------------------------------------------------------------------------

// The element a tensor index names: with every dimension indexed, that
// element; with one index, the element at that flat row-major position.
// Anything else, and an index out of range, stops the program (E0403).
// The `n` indices are the `int64_t` variadic arguments in `ap`.
static int64_t iris_tensor_offset(IrisTensor *t, int32_t n, va_list ap) {
  if (!t)
    iris_runtime_error("E0404", "indexing a tensor that does not exist");
  if (n == 0) {
    if (t->numel < 1)
      iris_runtime_error("E0403", "index 0 is out of bounds for length 0");
    return 0;
  }
  if (n == 1) {
    int64_t i = va_arg(ap, int64_t);
    if (i < 0 || i >= t->numel)
      iris_runtime_error("E0403", "index %lld is out of bounds for length %lld",
                         (long long)i, (long long)t->numel);
    return i;
  }
  if (n != t->ndim)
    iris_runtime_error("E0403",
                       "a tensor of rank %d takes %d indices, or one flat "
                       "index, but %d were given",
                       (int)t->ndim, (int)t->ndim, (int)n);
  int64_t off = 0;
  for (int32_t d = 0; d < n; d++) {
    int64_t i = va_arg(ap, int64_t);
    if (i < 0 || i >= t->shape[d])
      iris_runtime_error(
          "E0403",
          "index %lld is out of bounds for dimension %d of length %lld",
          (long long)i, (int)d, (long long)t->shape[d]);
    off = off * t->shape[d] + i;
  }
  return off;
}

/* Called by generated code for `t[i, j, ...]`: `n` indices follow, each an
 * `int64_t`. */
double iris_tensor_get_at(IrisTensor *t, int32_t n, ...) {
  va_list ap;
  va_start(ap, n);
  int64_t off = iris_tensor_offset(t, n, ap);
  va_end(ap);
  return (double)t->data[off];
}

/* `t[i, j, ...] = v`. */
void iris_tensor_set_at(IrisTensor *t, double v, int32_t n, ...) {
  va_list ap;
  va_start(ap, n);
  int64_t off = iris_tensor_offset(t, n, ap);
  va_end(ap);
  t->data[off] = (float)v;
}

// --- Allocation / lifecycle ------------------------------------------------

// The cache owns only idle buffers. A live tensor always owns its storage,
// so destroying or restarting the cache cannot invalidate a live tensor.
// Only exact-size blocks are reused to keep capacity accounting precise.
typedef struct IrisMemBlock {
  void *ptr;
  size_t size;
  struct IrisMemBlock *next;
} IrisMemBlock;

static IrisMemBlock *tensor_pool_head = NULL;
static int tensor_pool_enabled = 0;
static size_t tensor_pool_max_bytes = 0;
static size_t tensor_pool_cached = 0;
static pthread_mutex_t tensor_pool_mu = PTHREAD_MUTEX_INITIALIZER;

int64_t iris_tensor_pool_init(int64_t limit_bytes) {
  if (limit_bytes < 0 || (uint64_t)limit_bytes > SIZE_MAX)
    return -1;
  pthread_mutex_lock(&tensor_pool_mu);
  if (!tensor_pool_enabled) {
    tensor_pool_enabled = 1;
    tensor_pool_max_bytes = limit_bytes ? (size_t)limit_bytes : SIZE_MAX;
  }
  pthread_mutex_unlock(&tensor_pool_mu);
  return 0;
}

int64_t iris_tensor_pool_destroy(void) {
  pthread_mutex_lock(&tensor_pool_mu);
  IrisMemBlock *idle = tensor_pool_head;
  tensor_pool_head = NULL;
  tensor_pool_enabled = 0;
  tensor_pool_cached = tensor_pool_max_bytes = 0;
  pthread_mutex_unlock(&tensor_pool_mu);
  while (idle) {
    IrisMemBlock *next = idle->next;
    xfree(idle->ptr);
    free(idle);
    idle = next;
  }
  return 0;
}

static void *tensor_buffer_alloc(size_t bytes) {
  if (iris_active_ui_pool || !bytes)
    return xmalloc(bytes);
  pthread_mutex_lock(&tensor_pool_mu);
  IrisMemBlock **link = &tensor_pool_head;
  while (*link && (*link)->size != bytes)
    link = &(*link)->next;
  IrisMemBlock *block = *link;
  if (block) {
    *link = block->next;
    tensor_pool_cached -= bytes;
  }
  pthread_mutex_unlock(&tensor_pool_mu);
  if (!block)
    return xmalloc(bytes);
  void *ptr = block->ptr;
  free(block);
  return ptr;
}

static void tensor_buffer_release(void *ptr, size_t bytes) {
  // Frame-owned allocations cannot be kept past a frame reset.
  if (ptr && bytes && !iris_ui_pool_any) {
    pthread_mutex_lock(&tensor_pool_mu);
    if (tensor_pool_enabled && bytes <= tensor_pool_max_bytes - tensor_pool_cached) {
      IrisMemBlock *block = malloc(sizeof(*block));
      if (block) {
        *block = (IrisMemBlock){ptr, bytes, tensor_pool_head};
        tensor_pool_head = block;
        tensor_pool_cached += bytes;
        pthread_mutex_unlock(&tensor_pool_mu);
        return;
      }
    }
    pthread_mutex_unlock(&tensor_pool_mu);
  }
  xfree(ptr);
}

// Validate dimensions and the byte count before allocation or copying.
static int64_t tensor_element_count(int32_t ndim, const int64_t *shape) {
  if (ndim < 0 || (ndim && !shape) ||
      (uint64_t)ndim > PTRDIFF_MAX / sizeof(int64_t))
    return -1;
  int64_t count = 1;
  for (int32_t i = 0; i < ndim; ++i) {
    if (shape[i] < 0 || (shape[i] && count > INT64_MAX / shape[i]))
      return -1;
    count *= shape[i];
  }
  return (uint64_t)count <= PTRDIFF_MAX / sizeof(float) ? count : -1;
}

IrisTensor *iris_tensor_alloc(int32_t ndim, const int64_t *shape) {
  int64_t count = tensor_element_count(ndim, shape);
  if (count < 0) {
    iris_runtime_error("E0404", "invalid or oversized tensor shape");
    iris_fatal();
  }
  IrisTensor *t = xcalloc(1, sizeof(*t));
  t->ndim = ndim;
  t->numel = count;
  t->shape = xmalloc((size_t)ndim * sizeof(int64_t));
  if (ndim)
    memcpy(t->shape, shape, (size_t)ndim * sizeof(int64_t));
  t->data = tensor_buffer_alloc((size_t)count * sizeof(float));
  return t;
}

static void iris_tensor_free_one(IrisTensor *t) {
  if (t->ad_parent0)
    iris_release_kind(t->ad_parent0, IRIS_RC_TENSOR);
  if (t->ad_parent1)
    iris_release_kind(t->ad_parent1, IRIS_RC_TENSOR);
  tensor_buffer_release(t->data, (size_t)t->numel * sizeof(float));
  xfree(t->shape);
  xfree(t->grad);
  xfree(t);
}

// Tensors whose last owner went away while another tensor was being freed on
// this thread. Freeing the end of a long autodiff chain released each parent
// from inside its child's free, one stack frame per link, and overflowed the
// stack (known-issues #173); a nested free now waits here and the outermost
// free drains the queue.
static IRIS_THREAD_LOCAL IrisTensor **iris_tensor_free_queue = NULL;
static IRIS_THREAD_LOCAL size_t iris_tensor_free_len = 0;
static IRIS_THREAD_LOCAL size_t iris_tensor_free_cap = 0;
static IRIS_THREAD_LOCAL int iris_tensor_freeing = 0;

void iris_tensor_free(IrisTensor *t) {
  if (!t)
    return;
  if (iris_tensor_freeing) {
    if (iris_tensor_free_len == iris_tensor_free_cap) {
      size_t cap = iris_tensor_free_cap ? iris_tensor_free_cap * 2 : 64;
      IrisTensor **grown = (IrisTensor **)realloc(
          iris_tensor_free_queue, cap * sizeof(IrisTensor *));
      if (!grown) {
        iris_tensor_free_one(t); // no room to wait: free it now, as before
        return;
      }
      iris_tensor_free_queue = grown;
      iris_tensor_free_cap = cap;
    }
    iris_tensor_free_queue[iris_tensor_free_len++] = t;
    return;
  }
  iris_tensor_freeing = 1;
  for (;;) {
    iris_tensor_free_one(t);
    if (iris_tensor_free_len == 0)
      break;
    t = iris_tensor_free_queue[--iris_tensor_free_len];
  }
  iris_tensor_freeing = 0;
  free(iris_tensor_free_queue);
  iris_tensor_free_queue = NULL;
  iris_tensor_free_cap = 0;
}

IrisTensor *iris_tensor_zeros(int32_t ndim, const int64_t *shape) {
  IrisTensor *t = iris_tensor_alloc(ndim, shape);
  memset(t->data, 0, t->numel * sizeof(float));
  return t;
}

IrisTensor *iris_tensor_fill(int32_t ndim, const int64_t *shape, float val) {
  IrisTensor *t = iris_tensor_alloc(ndim, shape);
  for (int64_t i = 0; i < t->numel; i++)
    t->data[i] = val;
  return t;
}

// --- Element access --------------------------------------------------------

float iris_tensor_get(IrisTensor *t, int64_t flat_idx) {
  if (!t || flat_idx < 0 || flat_idx >= t->numel)
    return 0.0f;
  return t->data[flat_idx];
}

void iris_tensor_set(IrisTensor *t, int64_t flat_idx, float val) {
  if (!t || flat_idx < 0 || flat_idx >= t->numel)
    return;
  t->data[flat_idx] = val;
}

enum {
  IRIS_TAD_NONE = 0,
  IRIS_TAD_LEAF,
  IRIS_TAD_ADD,
  IRIS_TAD_SUB,
  IRIS_TAD_MUL,
  IRIS_TAD_DIV,
  IRIS_TAD_MATMUL,
  IRIS_TAD_NEG,
  IRIS_TAD_RELU,
  IRIS_TAD_SIGMOID,
  IRIS_TAD_TANH,
  IRIS_TAD_EXP,
  IRIS_TAD_LOG,
  IRIS_TAD_SQRT,
  IRIS_TAD_ABS,
  IRIS_TAD_SUM_ALL
};

static void iris_tensor_ad_attach(IrisTensor *out, int32_t op,
                                  IrisTensor *parent0, IrisTensor *parent1) {
  if (!out)
    return;
  if ((parent0 && parent0->requires_grad) ||
      (parent1 && parent1->requires_grad)) {
    out->requires_grad = 1;
    out->ad_op = op;
    // Edges own their operands until backward has finished with the graph.
    // Each edge needs its own reference, even when both point to x in x*x.
    if (parent0)
      iris_retain_kind(parent0, IRIS_RC_TENSOR);
    if (parent1)
      iris_retain_kind(parent1, IRIS_RC_TENSOR);
    out->ad_parent0 = parent0;
    out->ad_parent1 = parent1;
  }
}

// --- Matrix multiplication -------------------------------------------------
// Supports 2D matmul: (M,K) @ (K,N) -> (M,N)

IrisTensor *iris_tensor_matmul(IrisTensor *a, IrisTensor *b) {
  if (!a || !b || a->ndim < 2 || b->ndim < 2)
    return NULL;
  int64_t m = a->shape[a->ndim - 2];
  int64_t k = a->shape[a->ndim - 1];
  int64_t n = b->shape[b->ndim - 1];
  if (b->shape[b->ndim - 2] != k)
    return NULL;

  int64_t out_shape[2] = {m, n};
  IrisTensor *out = iris_tensor_zeros(2, out_shape);

  for (int64_t i = 0; i < m; i++) {
    for (int64_t l = 0; l < k; l++) {
      float a_il = a->data[i * k + l];
      for (int64_t j = 0; j < n; j++) {
        out->data[i * n + j] += a_il * b->data[l * n + j];
      }
    }
  }
  iris_tensor_ad_attach(out, IRIS_TAD_MATMUL, a, b);
  return out;
}

// --- Element-wise binary ops -----------------------------------------------

static IrisTensor *tensor_binop(IrisTensor *a, IrisTensor *b, int op) {
  if (!a || !b)
    iris_runtime_error(
        "E0404",
        "an element-wise tensor operation on a tensor that does not exist");
  if (a->numel != b->numel)
    iris_runtime_error("E0404", "tensor sizes differ: %lld and %lld elements",
                       (long long)a->numel, (long long)b->numel);
  IrisTensor *out = iris_tensor_alloc(a->ndim, a->shape);
  for (int64_t i = 0; i < a->numel; i++) {
    float x = a->data[i], y = b->data[i];
    switch (op) {
    case 0:
      out->data[i] = x + y;
      break;
    case 1:
      out->data[i] = x - y;
      break;
    case 2:
      out->data[i] = x * y;
      break;
    case 3:
      out->data[i] = x / y;
      break;
    default:
      out->data[i] = 0.0f;
      break;
    }
  }
  iris_tensor_ad_attach(out, IRIS_TAD_ADD + op, a, b);
  return out;
}

IrisTensor *iris_tensor_add(IrisTensor *a, IrisTensor *b) {
  return tensor_binop(a, b, 0);
}
IrisTensor *iris_tensor_sub(IrisTensor *a, IrisTensor *b) {
  return tensor_binop(a, b, 1);
}
IrisTensor *iris_tensor_mul(IrisTensor *a, IrisTensor *b) {
  return tensor_binop(a, b, 2);
}
IrisTensor *iris_tensor_div(IrisTensor *a, IrisTensor *b) {
  return tensor_binop(a, b, 3);
}

// --- Element-wise unary ops ------------------------------------------------

static IrisTensor *tensor_unary(IrisTensor *t, int op) {
  if (!t)
    return NULL;
  IrisTensor *out = iris_tensor_alloc(t->ndim, t->shape);
  for (int64_t i = 0; i < t->numel; i++) {
    float x = t->data[i];
    switch (op) {
    case 0:
      out->data[i] = -x;
      break; // neg
    case 1:
      out->data[i] = x > 0.0f ? x : 0.0f;
      break; // relu
    case 2:
      out->data[i] = 1.0f / (1.0f + expf(-x));
      break; // sigmoid
    case 3:
      out->data[i] = tanhf(x);
      break; // tanh
    case 4:
      out->data[i] = expf(x);
      break; // exp
    case 5:
      out->data[i] = logf(x);
      break; // log
    case 6:
      out->data[i] = sqrtf(x);
      break; // sqrt
    case 7:
      out->data[i] = fabsf(x);
      break; // abs
    default:
      out->data[i] = x;
      break;
    }
  }
  iris_tensor_ad_attach(out, IRIS_TAD_NEG + op, t, NULL);
  return out;
}

IrisTensor *iris_tensor_neg(IrisTensor *t) { return tensor_unary(t, 0); }
IrisTensor *iris_tensor_relu(IrisTensor *t) { return tensor_unary(t, 1); }
IrisTensor *iris_tensor_sigmoid(IrisTensor *t) { return tensor_unary(t, 2); }
IrisTensor *iris_tensor_tanh_act(IrisTensor *t) { return tensor_unary(t, 3); }
IrisTensor *iris_tensor_exp(IrisTensor *t) { return tensor_unary(t, 4); }
IrisTensor *iris_tensor_log(IrisTensor *t) { return tensor_unary(t, 5); }
IrisTensor *iris_tensor_sqrt(IrisTensor *t) { return tensor_unary(t, 6); }
IrisTensor *iris_tensor_abs(IrisTensor *t) { return tensor_unary(t, 7); }

// --- Reshape ---------------------------------------------------------------

IrisTensor *iris_tensor_reshape(IrisTensor *t, int32_t new_ndim,
                                const int64_t *new_shape) {
  if (!t)
    return NULL;
  int64_t new_numel = tensor_element_count(new_ndim, new_shape);
  if (new_numel != t->numel)
    iris_runtime_error("E0404", "tensor sizes differ: %lld and %lld elements",
                       (long long)t->numel, (long long)new_numel);

  IrisTensor *out = iris_tensor_alloc(new_ndim, new_shape);
  memcpy(out->data, t->data, out->numel * sizeof(float));
  return out;
}

// --- Transpose -------------------------------------------------------------
// General N-dim transpose with explicit axis permutation.

/* `naxes` and `axes`, as codegen passes them: no axes reverses the
 * dimensions. It took only `(t, axes)`, so the count codegen passed was
 * read as the axes pointer (known-issues #161). */
IrisTensor *iris_tensor_transpose(IrisTensor *t, int32_t naxes,
                                  const int32_t *axes) {
  if (!t)
    return NULL;
  int32_t ndim = t->ndim;
  if (ndim == 0)
    return iris_tensor_reshape(t, 0, NULL);
  if (naxes == 0 || !axes) {
    int32_t *reversed = xmalloc((size_t)ndim * sizeof(int32_t));
    for (int32_t i = 0; i < ndim; i++)
      reversed[i] = ndim - 1 - i;
    IrisTensor *out = iris_tensor_transpose(t, ndim, reversed);
    xfree(reversed);
    return out;
  }
  if (naxes != ndim)
    return NULL;

  // Check the permutation before indexing either the shape or the data.
  uint8_t *seen = xcalloc((size_t)ndim, sizeof(*seen));
  for (int32_t i = 0; i < ndim; i++) {
    if (axes[i] < 0 || axes[i] >= ndim || seen[axes[i]]) {
      xfree(seen);
      return NULL;
    }
    seen[axes[i]] = 1;
  }
  xfree(seen);
  int64_t *new_shape = xmalloc(ndim * sizeof(int64_t));
  for (int32_t i = 0; i < ndim; i++)
    new_shape[i] = t->shape[axes[i]];

  IrisTensor *out = iris_tensor_alloc(ndim, new_shape);
  if (!t->numel) {
    xfree(new_shape);
    return out;
  }

  // Compute strides for source tensor
  int64_t *src_strides = xmalloc(ndim * sizeof(int64_t));
  src_strides[ndim - 1] = 1;
  for (int32_t i = ndim - 2; i >= 0; i--)
    src_strides[i] = src_strides[i + 1] * t->shape[i + 1];

  // Compute strides for destination tensor
  int64_t *dst_strides = xmalloc(ndim * sizeof(int64_t));
  dst_strides[ndim - 1] = 1;
  for (int32_t i = ndim - 2; i >= 0; i--)
    dst_strides[i] = dst_strides[i + 1] * new_shape[i + 1];

  // Iterate over all elements using N-digit counter
  int64_t *coords = xcalloc(ndim, sizeof(int64_t));
  for (int64_t flat = 0; flat < t->numel; flat++) {
    // Compute source multi-index
    int64_t rem = flat;
    for (int32_t d = 0; d < ndim; d++) {
      coords[d] = rem / src_strides[d];
      rem %= src_strides[d];
    }
    // Compute destination flat index by permuting coords
    int64_t dst_flat = 0;
    for (int32_t d = 0; d < ndim; d++) {
      dst_flat += coords[axes[d]] * dst_strides[d];
    }
    out->data[dst_flat] = t->data[flat];
  }

  xfree(coords);
  xfree(src_strides);
  xfree(dst_strides);
  xfree(new_shape);
  return out;
}

// --- Reductions ------------------------------------------------------------
// Reduce along a single axis with sum/max/mean.

static IrisTensor *tensor_reduce(IrisTensor *t, int32_t axis, int keepdims,
                                 int op) {
  if (!t || axis < 0 || axis >= t->ndim)
    return NULL;

  int32_t ndim = t->ndim;
  int64_t axis_len = t->shape[axis];
  if (axis_len == 0)
    return NULL;

  // Compute output shape
  int32_t out_ndim = keepdims ? ndim : ndim - 1;
  if (out_ndim == 0)
    out_ndim = 1; // scalar result as 1D [1]
  int64_t *out_shape = xmalloc(out_ndim * sizeof(int64_t));
  int32_t j = 0;
  for (int32_t i = 0; i < ndim; i++) {
    if (i == axis) {
      if (keepdims)
        out_shape[j++] = 1;
    } else {
      out_shape[j++] = t->shape[i];
    }
  }
  if (j == 0) {
    out_shape[0] = 1;
    j = 1;
  }

  IrisTensor *out = iris_tensor_zeros(out_ndim, out_shape);
  if (!t->numel) {
    xfree(out_shape);
    return out;
  }

  int64_t outer_size = 1, inner_size = 1;
  for (int32_t i = 0; i < axis; i++)
    outer_size *= t->shape[i];
  for (int32_t i = axis + 1; i < ndim; i++)
    inner_size *= t->shape[i];

  // Initialize max to -inf if needed
  if (op == 1) { // max
    for (int64_t i = 0; i < out->numel; i++)
      out->data[i] = -INFINITY;
  }

  for (int64_t o = 0; o < outer_size; o++) {
    for (int64_t a = 0; a < axis_len; a++) {
      for (int64_t inn = 0; inn < inner_size; inn++) {
        int64_t src_idx = o * (axis_len * inner_size) + a * inner_size + inn;
        int64_t dst_idx = o * inner_size + inn;
        float v = t->data[src_idx];
        switch (op) {
        case 0:
          out->data[dst_idx] += v;
          break; // sum
        case 1:
          if (v > out->data[dst_idx])
            out->data[dst_idx] = v;
          break; // max
        case 2:
          out->data[dst_idx] += v;
          break; // mean (sum first, divide later)
        default:
          break;
        }
      }
    }
  }

  // For mean, divide by axis length
  if (op == 2) {
    for (int64_t i = 0; i < out->numel; i++)
      out->data[i] /= (float)axis_len;
  }

  xfree(out_shape);
  return out;
}

IrisTensor *iris_tensor_reduce_sum(IrisTensor *t, int32_t axis, int keepdims) {
  return tensor_reduce(t, axis, keepdims, 0);
}
IrisTensor *iris_tensor_reduce_max(IrisTensor *t, int32_t axis, int keepdims) {
  return tensor_reduce(t, axis, keepdims, 1);
}
IrisTensor *iris_tensor_reduce_mean(IrisTensor *t, int32_t axis, int keepdims) {
  return tensor_reduce(t, axis, keepdims, 2);
}

IrisTensor *iris_tensor_reduce_multi(IrisTensor *t, const char *op,
                                     int32_t n_axes, const int32_t *axes,
                                     int32_t keepdims) {
  if (!t || t->numel == 0)
    return NULL;
  int op_code = 0;
  if (op) {
    if (strcmp(op, "max") == 0)
      op_code = 1;
    else if (strcmp(op, "mean") == 0)
      op_code = 2;
  }
  if (n_axes == 1) {
    return tensor_reduce(t, axes[0], keepdims, op_code);
  }
  int32_t ndim = t->ndim;
  int *to_reduce = xcalloc((size_t)ndim, sizeof(int));
  if (n_axes <= 0) {
    for (int32_t i = 0; i < ndim; i++)
      to_reduce[i] = 1;
  } else {
    for (int32_t i = 0; i < n_axes; i++) {
      int32_t ax = axes[i];
      if (ax < 0)
        ax += ndim;
      if (ax >= 0 && ax < ndim)
        to_reduce[ax] = 1;
    }
  }

  IrisTensor *curr = t;
  int need_free = 0;
  for (int32_t ax = ndim - 1; ax >= 0; ax--) {
    if (to_reduce[ax]) {
      IrisTensor *next = tensor_reduce(curr, ax, 1, op_code);
      if (need_free)
        iris_tensor_free(curr);
      curr = next;
      need_free = 1;
    }
  }
  xfree(to_reduce);

  if (!curr)
    return NULL;

  if (!keepdims) {
    int32_t non_reduced_count = 0;
    for (int32_t i = 0; i < ndim; i++) {
      int is_red = 0;
      if (n_axes <= 0)
        is_red = 1;
      else {
        for (int32_t k = 0; k < n_axes; k++) {
          int32_t ax = axes[k];
          if (ax < 0)
            ax += ndim;
          if (ax == i) {
            is_red = 1;
            break;
          }
        }
      }
      if (!is_red)
        non_reduced_count++;
    }
    if (non_reduced_count == 0) {
      int64_t one_shape[1] = {1};
      IrisTensor *squeezed = iris_tensor_alloc(1, one_shape);
      squeezed->data[0] = curr->data[0];
      if (need_free)
        iris_tensor_free(curr);
      return squeezed;
    } else {
      int64_t *sq_shape = xmalloc((size_t)non_reduced_count * sizeof(int64_t));
      int32_t idx = 0;
      for (int32_t i = 0; i < ndim; i++) {
        int is_red = 0;
        if (n_axes <= 0)
          is_red = 1;
        else {
          for (int32_t k = 0; k < n_axes; k++) {
            int32_t ax = axes[k];
            if (ax < 0)
              ax += ndim;
            if (ax == i) {
              is_red = 1;
              break;
            }
          }
        }
        if (!is_red)
          sq_shape[idx++] = curr->shape[i];
      }
      IrisTensor *squeezed = iris_tensor_alloc(non_reduced_count, sq_shape);
      memcpy(squeezed->data, curr->data, (size_t)curr->numel * sizeof(float));
      xfree(sq_shape);
      if (need_free)
        iris_tensor_free(curr);
      return squeezed;
    }
  }

  return curr;
}

IrisTensor *iris_tensor_einsum(const char *notation, IrisTensor *a,
                               IrisTensor *b) {
  if (!notation || !a || !b)
    return NULL;
  const char *arrow = strstr(notation, "->");
  if (!arrow)
    return NULL;

  const char *comma = strchr(notation, ',');
  if (!comma || comma > arrow)
    return NULL;

  size_t lhs_len = (size_t)(comma - notation);
  char lhs[32] = {0};
  if (lhs_len >= sizeof(lhs))
    lhs_len = sizeof(lhs) - 1;
  strncpy(lhs, notation, lhs_len);

  size_t rhs_len = (size_t)(arrow - (comma + 1));
  char rhs[32] = {0};
  if (rhs_len >= sizeof(rhs))
    rhs_len = sizeof(rhs) - 1;
  strncpy(rhs, comma + 1, rhs_len);

  const char *out_str = arrow + 2;
  size_t out_len = strlen(out_str);

  int64_t dim_map[256] = {0};
  for (size_t i = 0; i < lhs_len && (int64_t)i < a->ndim; i++) {
    unsigned char c = (unsigned char)lhs[i];
    dim_map[c] = a->shape[i];
  }
  for (size_t i = 0; i < rhs_len && (int64_t)i < b->ndim; i++) {
    unsigned char c = (unsigned char)rhs[i];
    if (dim_map[c] != 0 && dim_map[c] != b->shape[i]) {
      return NULL;
    }
    dim_map[c] = b->shape[i];
  }

  int32_t out_ndim = (out_len == 0) ? 1 : (int32_t)out_len;
  int64_t *out_shape = xmalloc((size_t)out_ndim * sizeof(int64_t));
  if (out_len == 0) {
    out_shape[0] = 1;
  } else {
    for (size_t i = 0; i < out_len; i++) {
      unsigned char c = (unsigned char)out_str[i];
      out_shape[i] = dim_map[c] > 0 ? dim_map[c] : 1;
    }
  }

  IrisTensor *out = iris_tensor_zeros(out_ndim, out_shape);

  char contracted[32] = {0};
  size_t num_contracted = 0;
  for (size_t i = 0; i < lhs_len; i++) {
    char c = lhs[i];
    if (!strchr(out_str, c) && !strchr(contracted, c)) {
      contracted[num_contracted++] = c;
    }
  }
  for (size_t i = 0; i < rhs_len; i++) {
    char c = rhs[i];
    if (!strchr(out_str, c) && !strchr(contracted, c)) {
      contracted[num_contracted++] = c;
    }
  }

  int64_t contracted_numel = 1;
  int64_t contracted_sizes[32] = {0};
  int64_t contracted_strides[32] = {0};
  for (size_t i = 0; i < num_contracted; i++) {
    unsigned char c = (unsigned char)contracted[i];
    contracted_sizes[i] = dim_map[c] > 0 ? dim_map[c] : 1;
    contracted_numel *= contracted_sizes[i];
  }
  if (num_contracted > 0) {
    contracted_strides[num_contracted - 1] = 1;
    for (int i = (int)num_contracted - 2; i >= 0; i--) {
      contracted_strides[i] =
          contracted_strides[i + 1] * contracted_sizes[i + 1];
    }
  }

  int64_t *a_strides = xmalloc((size_t)a->ndim * sizeof(int64_t));
  a_strides[a->ndim - 1] = 1;
  for (int32_t i = a->ndim - 2; i >= 0; i--)
    a_strides[i] = a_strides[i + 1] * a->shape[i + 1];

  int64_t *b_strides = xmalloc((size_t)b->ndim * sizeof(int64_t));
  b_strides[b->ndim - 1] = 1;
  for (int32_t i = b->ndim - 2; i >= 0; i--)
    b_strides[i] = b_strides[i + 1] * b->shape[i + 1];

  int64_t *out_strides = xmalloc((size_t)out_ndim * sizeof(int64_t));
  out_strides[out_ndim - 1] = 1;
  for (int32_t i = out_ndim - 2; i >= 0; i--)
    out_strides[i] = out_strides[i + 1] * out_shape[i + 1];

  int64_t char_val[256] = {0};
  for (int64_t o_flat = 0; o_flat < out->numel; o_flat++) {
    int64_t rem = o_flat;
    for (size_t d = 0; d < out_len; d++) {
      unsigned char c = (unsigned char)out_str[d];
      char_val[c] = rem / out_strides[d];
      rem %= out_strides[d];
    }

    float acc = 0.0f;
    for (int64_t k_flat = 0; k_flat < contracted_numel; k_flat++) {
      int64_t krem = k_flat;
      for (size_t d = 0; d < num_contracted; d++) {
        unsigned char c = (unsigned char)contracted[d];
        char_val[c] = krem / contracted_strides[d];
        krem %= contracted_strides[d];
      }

      int64_t a_flat = 0;
      for (size_t d = 0; d < lhs_len && (int64_t)d < a->ndim; d++) {
        unsigned char c = (unsigned char)lhs[d];
        a_flat += char_val[c] * a_strides[d];
      }

      int64_t b_flat = 0;
      for (size_t d = 0; d < rhs_len && (int64_t)d < b->ndim; d++) {
        unsigned char c = (unsigned char)rhs[d];
        b_flat += char_val[c] * b_strides[d];
      }

      acc += a->data[a_flat] * b->data[b_flat];
    }
    out->data[o_flat] = acc;
  }

  xfree(a_strides);
  xfree(b_strides);
  xfree(out_strides);
  xfree(out_shape);
  return out;
}

IrisTensor *iris_tensor_einsum_single(const char *notation, IrisTensor *a) {
  if (!notation || !a)
    return NULL;
  const char *arrow = strstr(notation, "->");
  if (!arrow)
    return NULL;

  size_t lhs_len = (size_t)(arrow - notation);
  char lhs[32] = {0};
  if (lhs_len >= sizeof(lhs))
    lhs_len = sizeof(lhs) - 1;
  strncpy(lhs, notation, lhs_len);

  const char *out_str = arrow + 2;
  size_t out_len = strlen(out_str);

  int64_t dim_map[256] = {0};
  for (size_t i = 0; i < lhs_len && (int64_t)i < a->ndim; i++) {
    unsigned char c = (unsigned char)lhs[i];
    dim_map[c] = a->shape[i];
  }

  int32_t out_ndim = (out_len == 0) ? 1 : (int32_t)out_len;
  int64_t *out_shape = xmalloc((size_t)out_ndim * sizeof(int64_t));
  if (out_len == 0) {
    out_shape[0] = 1;
  } else {
    for (size_t i = 0; i < out_len; i++) {
      unsigned char c = (unsigned char)out_str[i];
      out_shape[i] = dim_map[c] > 0 ? dim_map[c] : 1;
    }
  }
  IrisTensor *out = iris_tensor_zeros(out_ndim, out_shape);

  int64_t *a_strides = xmalloc((size_t)a->ndim * sizeof(int64_t));
  a_strides[a->ndim - 1] = 1;
  for (int32_t i = a->ndim - 2; i >= 0; i--)
    a_strides[i] = a_strides[i + 1] * a->shape[i + 1];

  int64_t *out_strides = xmalloc((size_t)out_ndim * sizeof(int64_t));
  out_strides[out_ndim - 1] = 1;
  for (int32_t i = out_ndim - 2; i >= 0; i--)
    out_strides[i] = out_strides[i + 1] * out_shape[i + 1];

  int64_t coords[32] = {0};
  for (int64_t flat = 0; flat < a->numel; flat++) {
    int64_t rem = flat;
    for (int32_t d = 0; d < a->ndim; d++) {
      coords[d] = rem / a_strides[d];
      rem %= a_strides[d];
    }
    int valid = 1;
    for (size_t i = 0; i < lhs_len && (int64_t)i < a->ndim; i++) {
      for (size_t j = i + 1; j < lhs_len && (int64_t)j < a->ndim; j++) {
        if (lhs[i] == lhs[j] && coords[i] != coords[j]) {
          valid = 0;
          break;
        }
      }
      if (!valid)
        break;
    }
    if (!valid)
      continue;

    int64_t dst_flat = 0;
    if (out_len > 0) {
      for (size_t d = 0; d < out_len; d++) {
        char oc = out_str[d];
        for (size_t s = 0; s < lhs_len && (int64_t)s < a->ndim; s++) {
          if (lhs[s] == oc) {
            dst_flat += coords[s] * out_strides[d];
            break;
          }
        }
      }
    }
    out->data[dst_flat] += a->data[flat];
  }

  xfree(a_strides);
  xfree(out_strides);
  xfree(out_shape);
  return out;
}

// --- Define-by-run reverse-mode tensor autodiff ----------------------------

IrisTensor *iris_tensor_try_from_lists(IrisList *data, IrisList *shape) {
  if (!data || !shape || !shape->len || shape->len > INT32_MAX)
    return NULL;
  iris_list_ensure_boxed(shape);
  int32_t ndim = (int32_t)shape->len;
  int64_t *dims = xmalloc(allocation_bytes(shape->len, sizeof(int64_t)));
  for (int32_t i = 0; i < ndim; i++)
    dims[i] = iris_unbox_i64(shape->data[i]);
  int64_t count = tensor_element_count(ndim, dims);
  if (count < 0 || (uint64_t)count != data->len) {
    xfree(dims);
    return NULL;
  }
  IrisTensor *tensor = iris_tensor_alloc(ndim, dims);
  xfree(dims);
  iris_list_ensure_boxed(data);
  for (int64_t i = 0; i < tensor->numel; i++)
    tensor->data[i] = (float)iris_unbox_f64(data->data[i]);
  return tensor;
}

IrisTensor *iris_tensor_from_lists(IrisList *data, IrisList *shape) {
  IrisTensor *tensor = iris_tensor_try_from_lists(data, shape);
  if (!tensor)
    iris_runtime_error("E0404", "type error \xe2\x80\x94 invalid tensor shape for input data");
  return tensor;
}

IrisList *iris_tensor_to_list(IrisTensor *tensor) {
  IrisList *values = iris_list_new();
  if (!tensor)
    return values;
  for (int64_t i = 0; i < tensor->numel; i++)
    iris_list_push(values, iris_box_f64((double)tensor->data[i]));
  return values;
}

IrisTensor *iris_tensor_tape(IrisTensor *tensor) {
  if (!tensor)
    return NULL;
  if (tensor->ad_parent0)
    iris_release_kind(tensor->ad_parent0, IRIS_RC_TENSOR);
  if (tensor->ad_parent1)
    iris_release_kind(tensor->ad_parent1, IRIS_RC_TENSOR);
  tensor->requires_grad = 1;
  tensor->ad_op = IRIS_TAD_LEAF;
  tensor->ad_parent0 = tensor->ad_parent1 = NULL;
  return tensor;
}

IrisTensor *iris_tensor_sum_all(IrisTensor *tensor) {
  if (!tensor)
    return NULL;
  int64_t shape[1] = {1};
  IrisTensor *out = iris_tensor_zeros(1, shape);
  for (int64_t i = 0; i < tensor->numel; i++)
    out->data[0] += tensor->data[i];
  iris_tensor_ad_attach(out, IRIS_TAD_SUM_ALL, tensor, NULL);
  return out;
}

typedef struct {
  IrisTensor **data;
  size_t len;
  size_t cap;
} IrisTensorTopo;

// Open-addressing set of the tensors already walked. It replaces a scan of
// the whole order for every node, which made backward quadratic in the length
// of the graph (known-issues #173).
typedef struct {
  IrisTensor **slots;
  size_t cap; // a power of two, or 0
  size_t len;
} IrisTensorSeen;

static size_t iris_tensor_seen_slot(const IrisTensor *tensor, size_t mask) {
  uint64_t x = (uint64_t)(uintptr_t)tensor;
  x ^= x >> 33;
  x *= 0xff51afd7ed558ccdULL;
  x ^= x >> 33;
  return (size_t)x & mask;
}

// 1 if `tensor` was added, 0 if it was already there.
static int iris_tensor_seen_insert(IrisTensorSeen *seen, IrisTensor *tensor) {
  if ((seen->len + 1) * 2 > seen->cap) {
    size_t cap = seen->cap ? seen->cap * 2 : 64;
    IrisTensor **slots = xcalloc(cap, sizeof(IrisTensor *));
    for (size_t i = 0; i < seen->cap; i++) {
      IrisTensor *old = seen->slots[i];
      if (!old)
        continue;
      size_t j = iris_tensor_seen_slot(old, cap - 1);
      while (slots[j])
        j = (j + 1) & (cap - 1);
      slots[j] = old;
    }
    xfree(seen->slots);
    seen->slots = slots;
    seen->cap = cap;
  }
  size_t mask = seen->cap - 1;
  size_t i = iris_tensor_seen_slot(tensor, mask);
  while (seen->slots[i]) {
    if (seen->slots[i] == tensor)
      return 0;
    i = (i + 1) & mask;
  }
  seen->slots[i] = tensor;
  seen->len++;
  return 1;
}

static void iris_tensor_topo_append(IrisTensorTopo *topo, IrisTensor *tensor) {
  if (topo->len == topo->cap) {
    topo->cap = topo->cap ? topo->cap * 2 : 32;
    topo->data = xrealloc(topo->data, topo->cap * sizeof(IrisTensor *));
  }
  topo->data[topo->len++] = tensor;
}

// Every tensor `tensor` depends on, each once, each after its parents. A loop
// with its own stack rather than recursion, so a long chain cannot overflow
// the thread's stack (known-issues #173). An entry with the low bit set means
// "the parents are done, emit the tensor"; tensors are heap-allocated, so the
// bit is free.
static void iris_tensor_topo_collect(IrisTensor *tensor, IrisTensorTopo *topo) {
  IrisTensorSeen seen = {0};
  uintptr_t *stack = NULL;
  size_t len = 0, cap = 0;
#define IRIS_TENSOR_TOPO_PUSH(entry)                                           \
  do {                                                                         \
    if (len == cap) {                                                          \
      cap = cap ? cap * 2 : 64;                                                \
      stack = xrealloc(stack, cap * sizeof(uintptr_t));                        \
    }                                                                          \
    stack[len++] = (entry);                                                    \
  } while (0)
  IRIS_TENSOR_TOPO_PUSH((uintptr_t)tensor);
  while (len > 0) {
    uintptr_t entry = stack[--len];
    IrisTensor *cur = (IrisTensor *)(entry & ~(uintptr_t)1);
    if (entry & 1) {
      iris_tensor_topo_append(topo, cur);
      continue;
    }
    if (!cur || !cur->requires_grad || !iris_tensor_seen_insert(&seen, cur))
      continue;
    IRIS_TENSOR_TOPO_PUSH(entry | 1);
    // Pushed last-first so ad_parent0 is walked first, as before.
    IRIS_TENSOR_TOPO_PUSH((uintptr_t)cur->ad_parent1);
    IRIS_TENSOR_TOPO_PUSH((uintptr_t)cur->ad_parent0);
  }
#undef IRIS_TENSOR_TOPO_PUSH
  xfree(stack);
  xfree(seen.slots);
}

static void iris_tensor_grad_add(IrisTensor *tensor, int64_t index,
                                 float value) {
  if (!tensor || !tensor->requires_grad || index < 0 || index >= tensor->numel)
    return;
  if (!tensor->grad)
    tensor->grad = xcalloc((size_t)tensor->numel, sizeof(float));
  tensor->grad[index] += value;
}

int64_t iris_tensor_backward(IrisTensor *loss) {
  if (!loss || !loss->requires_grad)
    return 0;
  IrisTensorTopo topo = {0};
  iris_tensor_topo_collect(loss, &topo);
  for (size_t i = 0; i < topo.len; i++) {
    xfree(topo.data[i]->grad);
    topo.data[i]->grad = xcalloc((size_t)topo.data[i]->numel, sizeof(float));
  }
  for (int64_t i = 0; i < loss->numel; i++)
    loss->grad[i] = 1.0f;

  for (size_t pos = topo.len; pos-- > 0;) {
    IrisTensor *node = topo.data[pos];
    IrisTensor *a = node->ad_parent0;
    IrisTensor *b = node->ad_parent1;
    if (!node->grad)
      continue;
    switch (node->ad_op) {
    case IRIS_TAD_ADD:
    case IRIS_TAD_SUB:
    case IRIS_TAD_MUL:
    case IRIS_TAD_DIV:
      for (int64_t i = 0; i < node->numel; i++) {
        float g = node->grad[i];
        if (node->ad_op == IRIS_TAD_ADD) {
          iris_tensor_grad_add(a, i, g);
          iris_tensor_grad_add(b, i, g);
        } else if (node->ad_op == IRIS_TAD_SUB) {
          iris_tensor_grad_add(a, i, g);
          iris_tensor_grad_add(b, i, -g);
        } else if (node->ad_op == IRIS_TAD_MUL) {
          iris_tensor_grad_add(a, i, g * b->data[i]);
          iris_tensor_grad_add(b, i, g * a->data[i]);
        } else {
          iris_tensor_grad_add(a, i, g / b->data[i]);
          iris_tensor_grad_add(b, i,
                               -g * a->data[i] / (b->data[i] * b->data[i]));
        }
      }
      break;
    case IRIS_TAD_NEG:
    case IRIS_TAD_RELU:
    case IRIS_TAD_SIGMOID:
    case IRIS_TAD_TANH:
    case IRIS_TAD_EXP:
    case IRIS_TAD_LOG:
    case IRIS_TAD_SQRT:
    case IRIS_TAD_ABS:
      for (int64_t i = 0; i < node->numel; i++) {
        float x = a->data[i], local = 0.0f;
        switch (node->ad_op) {
        case IRIS_TAD_NEG:
          local = -1.0f;
          break;
        case IRIS_TAD_RELU:
          local = x > 0.0f ? 1.0f : 0.0f;
          break;
        case IRIS_TAD_SIGMOID: {
          float s = 1.0f / (1.0f + expf(-x));
          local = s * (1.0f - s);
          break;
        }
        case IRIS_TAD_TANH: {
          float t = tanhf(x);
          local = 1.0f - t * t;
          break;
        }
        case IRIS_TAD_EXP:
          local = expf(x);
          break;
        case IRIS_TAD_LOG:
          local = 1.0f / x;
          break;
        case IRIS_TAD_SQRT:
          local = 0.5f / sqrtf(x);
          break;
        case IRIS_TAD_ABS:
          local = x >= 0.0f ? 1.0f : -1.0f;
          break;
        default:
          break;
        }
        iris_tensor_grad_add(a, i, node->grad[i] * local);
      }
      break;
    case IRIS_TAD_SUM_ALL:
      for (int64_t i = 0; i < a->numel; i++)
        iris_tensor_grad_add(a, i, node->grad[0]);
      break;
    case IRIS_TAD_MATMUL: {
      int64_t m = a->shape[a->ndim - 2];
      int64_t k = a->shape[a->ndim - 1];
      int64_t n = b->shape[b->ndim - 1];
      for (int64_t i = 0; i < m; i++)
        for (int64_t p = 0; p < k; p++)
          for (int64_t j = 0; j < n; j++) {
            float g = node->grad[i * n + j];
            iris_tensor_grad_add(a, i * k + p, g * b->data[p * n + j]);
            iris_tensor_grad_add(b, p * n + j, a->data[i * k + p] * g);
          }
      break;
    }
    default:
      break;
    }
  }
  xfree(topo.data);
  return 1;
}

IrisTensor *iris_tensor_grad(IrisTensor *tensor) {
  if (!tensor)
    return NULL;
  IrisTensor *grad = iris_tensor_zeros(tensor->ndim, tensor->shape);
  if (tensor->grad)
    memcpy(grad->data, tensor->grad, (size_t)tensor->numel * sizeof(float));
  return grad;
}

double iris_tensor_item(IrisTensor *tensor) {
  return tensor && tensor->numel > 0 ? (double)tensor->data[0] : 0.0;
}

// ---------------------------------------------------------------------------
// Time / OS (Phase 97)
// ---------------------------------------------------------------------------

#ifdef _WIN32
#include <windows.h>
#else
#include <sys/time.h>
#include <unistd.h>
#endif

/* How many minutes the clock of this computer's time zone is ahead of UTC at
 * that moment, with its summer time. 0 where there is no time zone. */
int64_t iris_time_zone_minutes(int64_t epoch_s) {
#if defined(_WIN32)
  /* Hundreds of nanoseconds since 1601; the calendar begins there. */
  if (epoch_s < -11644387200LL)
    epoch_s = -11644387200LL;
  if (epoch_s > 253402214400LL)
    epoch_s = 253402214400LL;
  uint64_t ticks = (uint64_t)(epoch_s + 11644473600LL) * 10000000ULL;
  FILETIME utc = {(DWORD)ticks, (DWORD)(ticks >> 32)}, there;
  SYSTEMTIME day, local;
  if (!FileTimeToSystemTime(&utc, &day) ||
      !SystemTimeToTzSpecificLocalTimeEx(NULL, &day, &local) ||
      !SystemTimeToFileTime(&local, &there))
    return 0;
  uint64_t shown = ((uint64_t)there.dwHighDateTime << 32) | there.dwLowDateTime;
  return ((int64_t)shown - (int64_t)ticks) / 600000000LL;
#elif defined(__wasm__)
  (void)epoch_s;
  return 0;
#else
  time_t t = (time_t)epoch_s;
  struct tm local;
  tzset();
  return localtime_r(&t, &local) ? (int64_t)local.tm_gmtoff / 60 : 0;
#endif
}

int64_t iris_now_ms(void) {
#ifdef _WIN32
  FILETIME ft;
  GetSystemTimeAsFileTime(&ft);
  /* FILETIME is 100-ns intervals since 1601-01-01.
     Subtract epoch offset (1601→1970) then convert to ms. */
  uint64_t t = ((uint64_t)ft.dwHighDateTime << 32) | ft.dwLowDateTime;
  t -= 116444736000000000ULL; /* 1601→1970 in 100-ns ticks */
  return (int64_t)(t / 10000ULL);
#else
  struct timeval tv;
  gettimeofday(&tv, NULL);
  return (int64_t)tv.tv_sec * 1000 + (int64_t)tv.tv_usec / 1000;
#endif
}

/* Microseconds of a clock that never goes back, for measuring how long
 * something takes. Where it starts means nothing. */
int64_t iris_clock_us(void) {
#ifdef _WIN32
  LARGE_INTEGER now, rate;
  QueryPerformanceFrequency(&rate);
  QueryPerformanceCounter(&now);
  return now.QuadPart / rate.QuadPart * 1000000 +
         now.QuadPart % rate.QuadPart * 1000000 / rate.QuadPart;
#else
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return (int64_t)ts.tv_sec * 1000000 + (int64_t)ts.tv_nsec / 1000;
#endif
}

void iris_sleep_ms(int64_t ms) {
  /* The system calls take no more than some days, or a second. */
#ifdef _WIN32
  const int64_t most = 86400000;
#else
  const int64_t most = 999;
#endif
  do {
    int64_t part = ms < 0 ? 0 : ms > most ? most : ms;
#ifdef _WIN32
    Sleep((DWORD)part);
#else
    usleep((useconds_t)(part * 1000));
#endif
    ms -= part;
  } while (ms > 0);
}

// ---------------------------------------------------------------------------
// Struct / Tuple / Closure fallback helpers (opaque path)
// ---------------------------------------------------------------------------

/* iris_make_struct(ptr f0, ptr f1, …)
   — stores N boxed field values in a list-backed struct. */
IrisVal *iris_make_struct(int nfields, ...) {
  IrisList *l = iris_list_new();
  va_list ap;
  va_start(ap, nfields);
  for (int i = 0; i < nfields; i++) {
    IrisVal *v = va_arg(ap, IrisVal *);
    iris_list_push(l, v);
  }
  va_end(ap);
  IrisVal *r = iris_alloc_val(IRIS_TAG_STRUCT);
  r->ptr = l;
  return r;
}

IrisVal *iris_get_field(IrisVal *s, int32_t idx) {
  if (!s)
    return iris_box_i64(0);
  if (s->tag == IRIS_TAG_STRUCT) {
    IrisList *l = (IrisList *)s->ptr;
    return iris_list_get(l, (int64_t)idx);
  }
  return iris_box_i64(0);
}

IrisVal *iris_make_tuple(int nelems, ...) {
  IrisList *l = iris_list_new();
  va_list ap;
  va_start(ap, nelems);
  for (int i = 0; i < nelems; i++) {
    IrisVal *v = va_arg(ap, IrisVal *);
    iris_list_push(l, v);
  }
  va_end(ap);
  IrisVal *r = iris_alloc_val(IRIS_TAG_TUPLE);
  r->ptr = l;
  return r;
}

IrisVal *iris_get_element(IrisVal *t, int32_t idx) {
  if (!t)
    return iris_box_i64(0);
  if (t->tag == IRIS_TAG_TUPLE) {
    IrisList *l = (IrisList *)t->ptr;
    return iris_list_get(l, (int64_t)idx);
  }
  return iris_box_i64(0);
}

// ---------------------------------------------------------------------------
// IRIS language-facing ML runtime wrappers
// ---------------------------------------------------------------------------

typedef int (*IrisMlRunFn)(void *, IrisTensor **, size_t, IrisTensor ***,
                           size_t *);

static IrisVal *iris_mlrt_empty_tensor_pair(void) {
  IrisList *data = iris_list_new();
  IrisList *shape = iris_list_new();
  return iris_make_tuple(2, iris_box_list(data), iris_box_list(shape));
}

static IrisTensor *iris_mlrt_tensor_from_pair(IrisVal *pair) {
  if (!pair || pair->tag != IRIS_TAG_TUPLE)
    return NULL;

  IrisVal *data_val = iris_get_element(pair, 0);
  IrisVal *shape_val = iris_get_element(pair, 1);
  IrisList *data = iris_unbox_list(data_val);
  IrisList *shape_list = iris_unbox_list(shape_val);
  /* No dimensions at all is a single number. */
  int64_t ndim64 = iris_list_len(shape_list);
  if (ndim64 > INT32_MAX)
    return NULL;

  int32_t ndim = (int32_t)ndim64;
  int64_t *shape = xmalloc(allocation_bytes(ndim64, sizeof(int64_t)));
  for (int32_t i = 0; i < ndim; i++) {
    shape[i] = iris_unbox_i64(iris_list_get(shape_list, i));
  }

  if (tensor_element_count(ndim, shape) != iris_list_len(data)) {
    xfree(shape);
    return NULL;
  }
  IrisTensor *tensor = iris_tensor_alloc(ndim, shape);
  xfree(shape);

  for (int64_t i = 0; i < tensor->numel; i++) {
    tensor->data[i] = (float)iris_unbox_f64(iris_list_get(data, i));
  }
  return tensor;
}

static IrisVal *iris_mlrt_pair_from_tensor(IrisTensor *tensor) {
  if (!tensor)
    return iris_mlrt_empty_tensor_pair();

  IrisList *data = iris_list_new();
  IrisList *shape = iris_list_new();
  for (int64_t i = 0; i < tensor->numel; i++) {
    iris_list_push(data, iris_box_f64((double)tensor->data[i]));
  }
  for (int32_t i = 0; i < tensor->ndim; i++) {
    iris_list_push(shape, iris_box_i64(tensor->shape[i]));
  }
  return iris_make_tuple(2, iris_box_list(data), iris_box_list(shape));
}

static IrisList *iris_mlrt_empty_tensor_pair_unboxed(void) {
  IrisList *data = iris_list_new();
  IrisList *shape = iris_list_new();
  IrisList *t_list = iris_list_new();
  iris_list_push(t_list, iris_box_list(data));
  iris_list_push(t_list, iris_box_list(shape));
  return t_list;
}

static IrisVal *iris_mlrt_run_single(int64_t handle, IrisVal *input,
                                     IrisMlRunFn run_fn) {
  if (handle == 0 || !run_fn)
    return iris_mlrt_empty_tensor_pair();

  IrisTensor *native_input = iris_mlrt_tensor_from_pair(input);
  if (!native_input)
    return iris_mlrt_empty_tensor_pair();

  IrisTensor *inputs[1];
  inputs[0] = native_input;
  IrisTensor **outputs = NULL;
  size_t n_outputs = 0;
  int rc = run_fn((void *)(intptr_t)handle, inputs, 1, &outputs, &n_outputs);
  iris_tensor_free(native_input);

  if (rc != 0 || !outputs || n_outputs == 0) {
    if (outputs)
      free(outputs);
    return iris_mlrt_empty_tensor_pair();
  }

  IrisVal *result = iris_mlrt_pair_from_tensor(outputs[0]);

  for (size_t i = 0; i < n_outputs; i++) {
    if (outputs[i])
      iris_tensor_free(outputs[i]);
  }
  free(outputs);
  return result;
}

static void iris_mlrt_free_tensors(IrisTensor **tensors, int64_t n) {
  for (int64_t i = 0; i < n; i++) {
    if (tensors[i])
      iris_tensor_free(tensors[i]);
  }
  xfree(tensors);
}

/* Native tensors for every item of a list<MLTensor>, or NULL when any item
 * cannot form one. The runtimes are never handed a NULL input. */
static IrisTensor **iris_mlrt_tensors_from_list(IrisList *list, int64_t n) {
  IrisTensor **tensors = (IrisTensor **)xmalloc(sizeof(IrisTensor *) * (size_t)n);
  for (int64_t i = 0; i < n; i++) {
    tensors[i] = iris_mlrt_tensor_from_pair(iris_list_get(list, i));
    if (!tensors[i]) {
      iris_mlrt_free_tensors(tensors, i);
      return NULL;
    }
  }
  return tensors;
}

static IrisList *iris_mlrt_run_multi(int64_t handle, IrisList *inputs_list,
                                     IrisMlRunFn run_fn) {
  if (handle == 0 || !run_fn || !inputs_list) {
    return iris_list_new();
  }
  int64_t n_inputs = iris_list_len(inputs_list);
  if (n_inputs <= 0) {
    return iris_list_new();
  }

  IrisTensor **inputs_array = iris_mlrt_tensors_from_list(inputs_list, n_inputs);
  if (!inputs_array)
    return iris_list_new();

  IrisTensor **outputs_array = NULL;
  size_t n_outputs = 0;
  int rc = run_fn((void *)(intptr_t)handle, inputs_array, (size_t)n_inputs,
                  &outputs_array, &n_outputs);

  iris_mlrt_free_tensors(inputs_array, n_inputs);

  IrisList *out_list = iris_list_new();
  if (rc == 0 && outputs_array && n_outputs > 0) {
    for (size_t i = 0; i < n_outputs; i++) {
      if (outputs_array[i]) {
        iris_list_push(out_list, iris_mlrt_pair_from_tensor(outputs_array[i]));
        iris_tensor_free(outputs_array[i]);
      }
    }
  }
  if (outputs_array)
    free(outputs_array);

  return out_list;
}

#ifdef _WIN32
#define IRIS_EXPORT __declspec(dllexport)
#else
#define IRIS_EXPORT __attribute__((visibility("default")))
#endif

IRIS_EXPORT int64_t iris_mlrt_onnx_load(const char *model_path) {
  iris_sandbox_require_ffi("onnxruntime");
  iris_sandbox_require_fs_read(model_path);
  return (int64_t)(intptr_t)iris_onnx_session_create(model_path);
}

IRIS_EXPORT int64_t iris_mlrt_onnx_free(int64_t session) {
  iris_onnx_session_free((void *)(intptr_t)session);
  return 0;
}

IRIS_EXPORT IrisVal *iris_mlrt_onnx_run(int64_t session, IrisVal *input) {
  return iris_mlrt_run_single(session, input, iris_onnx_session_run);
}

IRIS_EXPORT IrisList *iris_mlrt_onnx_run_multi(int64_t session,
                                               IrisList *inputs_list) {
  return iris_mlrt_run_multi(session, inputs_list, iris_onnx_session_run);
}

/* ---------------------------------------------------------------------------
 * LibTorch plugin (loaded at runtime).
 *
 * LibTorch exposes a C++ API, so unlike ONNX/TensorFlow it cannot be dlopen'd
 * directly — the mangled symbols and C++ ABI make that impractical. Instead
 * pytorch_shim.cpp (which already declares its entry points `extern "C"`) is
 * built into a *separate* shared library that links LibTorch, and the core
 * runtime resolves those four C symbols from it on first use.
 *
 * The upshot: iris_runtime.o never references LibTorch, so it stays identical
 * whether or not the SDK is installed — which is what lets us ship one
 * prebuilt runtime object per target.
 * ------------------------------------------------------------------------- */

typedef void *(*fn_iris_pytorch_load)(const char *);
typedef int (*fn_iris_pytorch_run)(void *, IrisTensor **, size_t,
                                   IrisTensor ***, size_t *);
typedef void (*fn_iris_pytorch_free)(void *);
typedef double (*fn_iris_pytorch_train_step)(void *, IrisTensor **, size_t,
                                             IrisTensor **, size_t, double);

static fn_iris_pytorch_load p_iris_pytorch_load = NULL;
static fn_iris_pytorch_run p_iris_pytorch_run = NULL;
static fn_iris_pytorch_free p_iris_pytorch_free = NULL;
static fn_iris_pytorch_train_step p_iris_pytorch_train_step = NULL;

/* Find the LibTorch plugin and its functions: 1 when it is usable. */
static int iris_torch_load(void) {
  static const char *const candidates[] = {
#ifdef _WIN32
      "iris_torch_plugin.dll",
#elif defined(__APPLE__)
      "libiris_torch_plugin.dylib",
#else
      "libiris_torch_plugin.so",
#endif
  };

  void *lib = NULL;
  for (size_t i = 0; i < sizeof(candidates) / sizeof(candidates[0]); ++i) {
#ifdef _WIN32
    lib = (void *)LoadLibraryA(candidates[i]);
#else
    lib = dlopen(candidates[i], RTLD_LAZY);
#endif
    if (lib)
      break;
  }

  if (!lib) {
    fprintf(stderr,
            "iris: LibTorch plugin (iris_torch_plugin) not found. It must be "
            "built once against your LibTorch install and placed next to the "
            "binary or on the library search path. "
            "See docs/ml-backends.md.\n");
    return 0;
  }

#ifdef _WIN32
#define IRIS_TORCH_SYM(n) (void *)GetProcAddress((HMODULE)lib, n)
#else
#define IRIS_TORCH_SYM(n) dlsym(lib, n)
#endif
  p_iris_pytorch_load =
      (fn_iris_pytorch_load)IRIS_TORCH_SYM("iris_pytorch_load");
  p_iris_pytorch_run = (fn_iris_pytorch_run)IRIS_TORCH_SYM("iris_pytorch_run");
  p_iris_pytorch_free =
      (fn_iris_pytorch_free)IRIS_TORCH_SYM("iris_pytorch_free");
  p_iris_pytorch_train_step =
      (fn_iris_pytorch_train_step)IRIS_TORCH_SYM("iris_pytorch_train_step");
  // Older plugins resolve the allocator themselves.
  typedef void (*SetTensorAllocator)(IrisTensor *(*)(int32_t, const int64_t *));
  SetTensorAllocator set_allocator =
      (SetTensorAllocator)IRIS_TORCH_SYM("iris_pytorch_set_allocator");
  if (set_allocator)
    set_allocator(iris_tensor_alloc);
#undef IRIS_TORCH_SYM

  if (!p_iris_pytorch_load || !p_iris_pytorch_run || !p_iris_pytorch_free ||
      !p_iris_pytorch_train_step) {
    fprintf(stderr, "iris: LibTorch plugin is missing required symbols — "
                    "rebuild it against this version of IRIS.\n");
    return 0;
  }
  return 1;
}

/* Whether the LibTorch plugin is usable. The first caller looks for it, once,
 * while the others wait: they must not see half of its functions. */
static int iris_torch_available(void) {
  static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
  static int state = -1; /* -1 unknown, 0 unavailable, 1 ready */
  iris_sandbox_require_ffi("iris_torch_plugin");
  pthread_mutex_lock(&mu);
  if (state < 0)
    state = iris_torch_load();
  int ready = state;
  pthread_mutex_unlock(&mu);
  return ready;
}

IRIS_EXPORT int64_t iris_mlrt_pytorch_load(const char *model_path) {
  iris_sandbox_require_ffi("libtorch");
  iris_sandbox_require_fs_read(model_path);
  if (!iris_torch_available())
    return 0;
  return (int64_t)(intptr_t)p_iris_pytorch_load(model_path);
}

IRIS_EXPORT int64_t iris_mlrt_pytorch_free(int64_t model) {
  if (!iris_torch_available())
    return 0;
  p_iris_pytorch_free((void *)(intptr_t)model);
  return 0;
}

IRIS_EXPORT IrisVal *iris_mlrt_pytorch_run(int64_t model, IrisVal *input) {
  if (!iris_torch_available())
    return iris_mlrt_empty_tensor_pair();
  return iris_mlrt_run_single(model, input, p_iris_pytorch_run);
}

IRIS_EXPORT IrisList *iris_mlrt_pytorch_run_multi(int64_t model,
                                                  IrisList *inputs_list) {
  if (!iris_torch_available())
    return iris_list_new();
  return iris_mlrt_run_multi(model, inputs_list, p_iris_pytorch_run);
}

/* The loss, or NaN when the step fails: 0 would be a perfect one. */
IRIS_EXPORT double iris_mlrt_pytorch_train_step(int64_t model,
                                                IrisList *inputs_list,
                                                IrisList *targets_list,
                                                double lr) {
  if (!iris_torch_available())
    return NAN;
  if (model == 0 || !inputs_list || !targets_list) {
    return NAN;
  }
  int64_t n_inputs = iris_list_len(inputs_list);
  int64_t n_targets = iris_list_len(targets_list);
  if (n_inputs <= 0 || n_targets <= 0)
    return NAN;

  IrisTensor **inputs_array = iris_mlrt_tensors_from_list(inputs_list, n_inputs);
  if (!inputs_array)
    return NAN;
  IrisTensor **targets_array =
      iris_mlrt_tensors_from_list(targets_list, n_targets);
  if (!targets_array) {
    iris_mlrt_free_tensors(inputs_array, n_inputs);
    return NAN;
  }

  double loss = p_iris_pytorch_train_step((void *)(intptr_t)model, inputs_array,
                                          (size_t)n_inputs, targets_array,
                                          (size_t)n_targets, lr);

  iris_mlrt_free_tensors(inputs_array, n_inputs);
  iris_mlrt_free_tensors(targets_array, n_targets);
  return loss;
}

/* The interpreter's entry points to the LibTorch plugin, whose functions are
 * resolved above and private to this file. They take native tensors the
 * caller owns and leave *outputs NULL and *n_outputs 0 when nothing ran. */
IRIS_EXPORT int iris_mlrt_pytorch_run_tensors(int64_t model,
                                              IrisTensor **inputs,
                                              size_t n_inputs,
                                              IrisTensor ***outputs,
                                              size_t *n_outputs) {
  if (!outputs || !n_outputs)
    return -1;
  *outputs = NULL;
  *n_outputs = 0;
  if (model == 0 || !inputs || n_inputs == 0 || !iris_torch_available())
    return -1;
  return p_iris_pytorch_run((void *)(intptr_t)model, inputs, n_inputs, outputs,
                            n_outputs);
}

IRIS_EXPORT double iris_mlrt_pytorch_train_step_tensors(
    int64_t model, IrisTensor **inputs, size_t n_inputs, IrisTensor **targets,
    size_t n_targets, double lr) {
  if (model == 0 || !inputs || !targets || n_inputs == 0 || n_targets == 0 ||
      !iris_torch_available())
    return NAN;
  return p_iris_pytorch_train_step((void *)(intptr_t)model, inputs, n_inputs,
                                   targets, n_targets, lr);
}

IRIS_EXPORT int64_t iris_mlrt_tf_load(const char *model_path) {
  iris_sandbox_require_ffi("tensorflow");
  iris_sandbox_require_fs_read(model_path);
  return (int64_t)(intptr_t)iris_tf_load_saved_model(model_path);
}

IRIS_EXPORT int64_t iris_mlrt_tf_free(int64_t model) {
  iris_tf_free((void *)(intptr_t)model);
  return 0;
}

IRIS_EXPORT IrisVal *iris_mlrt_tf_run(int64_t model, IrisVal *input) {
  return iris_mlrt_run_single(model, input, iris_tf_run);
}

IRIS_EXPORT IrisList *iris_mlrt_tf_run_multi(int64_t model,
                                             IrisList *inputs_list) {
  return iris_mlrt_run_multi(model, inputs_list, iris_tf_run);
}

/* Closure: stores a function pointer and captured environment. */
typedef struct {
  void *fn;           /* function pointer */
  IrisList *captures; /* captured values */
} IrisClosure;

IrisVal *iris_make_closure(void *fn, int ncaptures, ...) {
  IrisClosure *c = (IrisClosure *)xmalloc(sizeof(IrisClosure));
  c->fn = fn;
  c->captures = iris_list_new();
  va_list ap;
  va_start(ap, ncaptures);
  for (int i = 0; i < ncaptures; i++) {
    IrisVal *v = va_arg(ap, IrisVal *);
    iris_list_push(c->captures, v);
  }
  va_end(ap);
  IrisVal *r = iris_alloc_val(IRIS_TAG_CLOSURE);
  r->ptr = c;
  return r;
}

/* ---- Trait-object (dyn Trait) helpers (Phase 91) ---- */

/* Layout: { void* data, void* vtable_id } handled as a small heap object. */
static IrisVal *iris_make_trait_object_impl(void *data, void *vtable_id) {
  struct IrisTraitObject {
    void *data;
    void *vtable_id;
  };
  struct IrisTraitObject *p =
      (struct IrisTraitObject *)xmalloc(sizeof(struct IrisTraitObject));
  p->data = data;
  p->vtable_id = vtable_id;
  if (data)
    iris_retain_kind(data, IRIS_RC_NATIVE_OBJECT);
  IrisVal *r = iris_alloc_val(IRIS_TAG_TRAIT_OBJECT);
  r->ptr = p;
  return r;
}

IrisVal *iris_make_trait_object(void *data, void *vtable_id) {
  return iris_make_trait_object_impl(data, vtable_id);
}

/* ---- Closure accessor helpers (called from generated LLVM IR) ---- */

void *iris_closure_fn(IrisVal *closure) {
  return ((IrisClosure *)closure->ptr)->fn;
}

int iris_closure_ncaptures(IrisVal *closure) {
  return ((IrisClosure *)closure->ptr)->captures->len;
}

IrisVal *iris_closure_get_capture(IrisVal *closure, int idx) {
  return ((IrisClosure *)closure->ptr)->captures->data[idx];
}

/* ======================================================================== */
/*  Terminal / Interactive Input                                            */
/* ======================================================================== */

/* One key of the terminal at once, or else one byte of the input: -1 at its
 * end. On Windows, a key without a character is its scan code below zero. */
int64_t iris_read_key(void) {
  fflush(stdout);
#if defined(__wasm__)
  return (int64_t)getchar();
#elif defined(_WIN32)
  DWORD mode;
  if (!GetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), &mode))
    return (int64_t)getchar();
  int c = _getch();
  return c == 0 || c == 224 ? -(int64_t)_getch() : (int64_t)c;
#else
  struct termios old, raw;
  int terminal = tcgetattr(STDIN_FILENO, &old) == 0;
  if (terminal) {
    raw = old;
    raw.c_lflag &= ~(tcflag_t)(ICANON | ECHO);
    raw.c_cc[VMIN] = 1;
    raw.c_cc[VTIME] = 0;
    tcsetattr(STDIN_FILENO, TCSANOW, &raw);
  }
  int c = getchar();
  if (terminal)
    tcsetattr(STDIN_FILENO, TCSANOW, &old);
  return (int64_t)c;
#endif
}

/* A line that the terminal does not show while it is typed. */
char *iris_read_password(const char *prompt) {
  if (prompt && *prompt)
    fputs(prompt, stdout);
  fflush(stdout);
  char *line = NULL;
#if defined(_WIN32)
  line = win_console_line(1);
  if (line)
    line[strcspn(line, "\r\n")] = '\0';
#elif !defined(__wasm__)
  struct termios old, hidden;
  int terminal = tcgetattr(STDIN_FILENO, &old) == 0;
  if (terminal) {
    hidden = old;
    hidden.c_lflag &= ~(tcflag_t)ECHO;
    tcsetattr(STDIN_FILENO, TCSANOW, &hidden);
  }
#endif
  if (!line)
    line = read_stdin_line();
#if !defined(_WIN32) && !defined(__wasm__)
  if (terminal) {
    tcsetattr(STDIN_FILENO, TCSANOW, &old);
    putchar('\n'); /* the Enter key was not shown; a Windows console shows it */
  }
#endif
  char *text = xstrdup(line ? line : "");
  free(line);
  return text;
}

/* Returns 0: the builtin gives back an `i64`. */
int64_t iris_term_clear(void) {
#ifdef _WIN32
  if (!win_takes_escapes()) {
    HANDLE h = GetStdHandle(STD_OUTPUT_HANDLE);
    CONSOLE_SCREEN_BUFFER_INFO csbi;
    if (!GetConsoleScreenBufferInfo(h, &csbi))
      return 0;
    DWORD cells = csbi.dwSize.X * csbi.dwSize.Y, written;
    COORD origin = {0, 0};
    FillConsoleOutputCharacter(h, ' ', cells, origin, &written);
    FillConsoleOutputAttribute(h, csbi.wAttributes, cells, origin, &written);
    SetConsoleCursorPosition(h, origin);
    return 0;
  }
#endif
  fputs("\033[2J\033[H", stdout);
  fflush(stdout);
  return 0;
}

/* Returns 0: the builtin gives back an `i64`. */
int64_t iris_term_cursor(int64_t row, int64_t col) {
#ifdef _WIN32
  if (!win_takes_escapes()) {
    COORD pos = {(SHORT)(col - 1), (SHORT)(row - 1)};
    SetConsoleCursorPosition(GetStdHandle(STD_OUTPUT_HANDLE), pos);
    return 0;
  }
#endif
  printf("\033[%lld;%lldH", (long long)row, (long long)col);
  fflush(stdout);
  return 0;
}

/* Returns 0: the builtin gives back an `i64`. */
int64_t iris_term_show_cursor(int64_t show) {
#ifdef _WIN32
  CONSOLE_CURSOR_INFO ci;
  if (!win_takes_escapes()) {
    if (GetConsoleCursorInfo(GetStdHandle(STD_OUTPUT_HANDLE), &ci)) {
      ci.bVisible = show ? TRUE : FALSE;
      SetConsoleCursorInfo(GetStdHandle(STD_OUTPUT_HANDLE), &ci);
    }
    return 0;
  }
#endif
  fputs(show ? "\033[?25h" : "\033[?25l", stdout);
  fflush(stdout);
  return 0;
}

/* Returns 0: the builtin gives back an `i64`. */
int64_t iris_term_set_color(int64_t fg, int64_t bg) {
  /* ANSI 256-color: foreground=38;5;N, background=48;5;N */
#ifdef _WIN32
  win_takes_escapes();
#endif
  if (fg >= 0)
    printf("\033[38;5;%lldm", (long long)fg);
  if (bg >= 0)
    printf("\033[48;5;%lldm", (long long)bg);
  fflush(stdout);
  return 0;
}

/* Returns 0: the builtin gives back an `i64`. */
int64_t iris_term_reset(void) {
  fputs("\033[0m", stdout);
  fflush(stdout);
  return 0;
}

/* The size of the terminal: 24 rows of 80 when the output is none. */
static int64_t term_size(int columns) {
#if defined(__wasm__)
#elif defined(_WIN32)
  CONSOLE_SCREEN_BUFFER_INFO csbi;
  if (GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &csbi))
    return columns ? csbi.srWindow.Right - csbi.srWindow.Left + 1
                   : csbi.srWindow.Bottom - csbi.srWindow.Top + 1;
#else
  struct winsize w;
  if (ioctl(STDOUT_FILENO, TIOCGWINSZ, &w) == 0 && w.ws_row > 0 && w.ws_col > 0)
    return columns ? w.ws_col : w.ws_row;
#endif
  return columns ? 80 : 24;
}

int64_t iris_term_rows(void) { return term_size(0); }

int64_t iris_term_cols(void) { return term_size(1); }

/* ======================================================================== */
/*  UDP / TCP Networking                                                     */
/* ======================================================================== */

/* Forward declarations — Winsock lazy loader defined below. */
#ifdef _WIN32
static inline uint16_t iris_bswap16(uint16_t x) {
  return (uint16_t)((x << 8) | (x >> 8));
}
static inline uint32_t iris_bswap32(uint32_t x) {
  return ((x & 0x000000ffU) << 24) | ((x & 0x0000ff00U) << 8) |
         ((x & 0x00ff0000U) >> 8) | ((x & 0xff000000U) >> 24);
}
static int iris_load_ws2(void);
static void ensure_wsa(void);

typedef int(WSAAPI *iris_fn_WSAStartup_t)(WORD, LPWSADATA);
typedef SOCKET(WSAAPI *iris_fn_socket_t)(int, int, int);
typedef int(WSAAPI *iris_fn_closesocket_t)(SOCKET);
typedef int(WSAAPI *iris_fn_bind_t)(SOCKET, const struct sockaddr *, int);
typedef int(WSAAPI *iris_fn_listen_t)(SOCKET, int);
typedef SOCKET(WSAAPI *iris_fn_accept_t)(SOCKET, struct sockaddr *, int *);
typedef int(WSAAPI *iris_fn_connect_t)(SOCKET, const struct sockaddr *, int);
typedef int(WSAAPI *iris_fn_send_t)(SOCKET, const char *, int, int);
typedef int(WSAAPI *iris_fn_recv_t)(SOCKET, char *, int, int);
typedef int(WSAAPI *iris_fn_sendto_t)(SOCKET, const char *, int, int,
                                      const struct sockaddr *, int);
typedef int(WSAAPI *iris_fn_recvfrom_t)(SOCKET, char *, int, int,
                                        struct sockaddr *, int *);
typedef int(WSAAPI *iris_fn_setsockopt_t)(SOCKET, int, int, const char *, int);
typedef int(WSAAPI *iris_fn_shutdown_t)(SOCKET, int);
typedef int(WSAAPI *iris_fn_getaddrinfo_t)(PCSTR, PCSTR, const ADDRINFOA *,
                                           PADDRINFOA *);
typedef void(WSAAPI *iris_fn_freeaddrinfo_t)(PADDRINFOA);
typedef int(WSAAPI *iris_fn_inet_pton_t)(INT, PCSTR, PVOID);
typedef PCSTR(WSAAPI *iris_fn_inet_ntop_t)(INT, const VOID *, PSTR, size_t);
typedef int(WSAAPI *iris_fn_getpeername_t)(SOCKET, struct sockaddr *, int *);
typedef int(WSAAPI *iris_fn_WSAPoll_t)(WSAPOLLFD *, ULONG, INT);

static pthread_mutex_t iris_ws2_mu = PTHREAD_MUTEX_INITIALIZER;
static int iris_ws2_state = 0; /* 0 = unloaded, 1 = ok, -1 = failed */
static iris_fn_WSAStartup_t p_WSAStartup = NULL;
static iris_fn_socket_t p_socket = NULL;
static iris_fn_closesocket_t p_closesocket = NULL;
static iris_fn_bind_t p_bind = NULL;
static iris_fn_listen_t p_listen = NULL;
static iris_fn_accept_t p_accept = NULL;
static iris_fn_connect_t p_connect = NULL;
static iris_fn_send_t p_send = NULL;
static iris_fn_recv_t p_recv = NULL;
static iris_fn_sendto_t p_sendto = NULL;
static iris_fn_recvfrom_t p_recvfrom = NULL;
static iris_fn_setsockopt_t p_setsockopt = NULL;
static iris_fn_shutdown_t p_shutdown = NULL;
static iris_fn_getaddrinfo_t p_getaddrinfo = NULL;
static iris_fn_freeaddrinfo_t p_freeaddrinfo = NULL;
static iris_fn_inet_pton_t p_inet_pton = NULL;
static iris_fn_inet_ntop_t p_inet_ntop = NULL;
static iris_fn_getpeername_t p_getpeername = NULL;
static iris_fn_WSAPoll_t p_WSAPoll = NULL;

static int iris_load_ws2(void) {
  pthread_mutex_lock(&iris_ws2_mu);
  if (iris_ws2_state != 0) {
    int ok = (iris_ws2_state == 1);
    pthread_mutex_unlock(&iris_ws2_mu);
    return ok;
  }
  HMODULE mod = LoadLibraryA("ws2_32.dll");
  if (!mod) {
    iris_ws2_state = -1;
    pthread_mutex_unlock(&iris_ws2_mu);
    return 0;
  }
  p_WSAStartup =
      (iris_fn_WSAStartup_t)(void *)GetProcAddress(mod, "WSAStartup");
  p_socket = (iris_fn_socket_t)(void *)GetProcAddress(mod, "socket");
  p_closesocket =
      (iris_fn_closesocket_t)(void *)GetProcAddress(mod, "closesocket");
  p_bind = (iris_fn_bind_t)(void *)GetProcAddress(mod, "bind");
  p_listen = (iris_fn_listen_t)(void *)GetProcAddress(mod, "listen");
  p_accept = (iris_fn_accept_t)(void *)GetProcAddress(mod, "accept");
  p_connect = (iris_fn_connect_t)(void *)GetProcAddress(mod, "connect");
  p_send = (iris_fn_send_t)(void *)GetProcAddress(mod, "send");
  p_recv = (iris_fn_recv_t)(void *)GetProcAddress(mod, "recv");
  p_sendto = (iris_fn_sendto_t)(void *)GetProcAddress(mod, "sendto");
  p_recvfrom = (iris_fn_recvfrom_t)(void *)GetProcAddress(mod, "recvfrom");
  p_setsockopt =
      (iris_fn_setsockopt_t)(void *)GetProcAddress(mod, "setsockopt");
  p_shutdown = (iris_fn_shutdown_t)(void *)GetProcAddress(mod, "shutdown");
  p_getaddrinfo =
      (iris_fn_getaddrinfo_t)(void *)GetProcAddress(mod, "getaddrinfo");
  p_freeaddrinfo =
      (iris_fn_freeaddrinfo_t)(void *)GetProcAddress(mod, "freeaddrinfo");
  p_inet_pton = (iris_fn_inet_pton_t)(void *)GetProcAddress(mod, "inet_pton");
  p_inet_ntop = (iris_fn_inet_ntop_t)(void *)GetProcAddress(mod, "inet_ntop");
  p_getpeername =
      (iris_fn_getpeername_t)(void *)GetProcAddress(mod, "getpeername");
  p_WSAPoll = (iris_fn_WSAPoll_t)(void *)GetProcAddress(mod, "WSAPoll");
  int ok =
      (p_WSAStartup && p_socket && p_closesocket && p_bind && p_listen &&
       p_accept && p_connect && p_send && p_recv && p_sendto && p_recvfrom &&
       p_setsockopt && p_shutdown && p_getaddrinfo && p_freeaddrinfo &&
       p_inet_pton && p_inet_ntop && p_getpeername && p_WSAPoll);
  iris_ws2_state = ok ? 1 : -1;
  pthread_mutex_unlock(&iris_ws2_mu);
  return ok;
}
#endif

static int64_t iris_udp_open_raw(int64_t port);
int64_t iris_udp_open(int64_t port) {
  iris_sandbox_require_conn_open("0.0.0.0");
  int64_t fd = iris_udp_open_raw(port);
  iris_sandbox_track_conn_open(fd);
  return fd;
}

static int64_t iris_udp_open_raw(int64_t port) {
#ifdef __IRIS_WASM_STUB
  (void)port;
  return -1; /* no networking on WASM P1 */
#elif defined(_WIN32)
  ensure_wsa();
  if (!iris_load_ws2())
    return -1;
  SOCKET s = p_socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
  if (s == INVALID_SOCKET)
    return -1;
  if (port > 0) {
    struct sockaddr_in addr = {0};
    addr.sin_family = AF_INET;
    addr.sin_port = iris_bswap16((uint16_t)port);
    addr.sin_addr.s_addr = INADDR_ANY;
    if (p_bind(s, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
      p_closesocket(s);
      return -1;
    }
  }
  return (int64_t)s;
#else
  int s = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
  if (s < 0)
    return -1;
  if (port > 0) {
    struct sockaddr_in addr = {0};
    addr.sin_family = AF_INET;
    addr.sin_port = htons((uint16_t)port);
    addr.sin_addr.s_addr = INADDR_ANY;
    if (bind(s, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
      close(s);
      return -1;
    }
  }
  return (int64_t)s;
#endif
}

#ifndef __IRIS_WASM_STUB
static int64_t iris_udp_send_impl(int64_t fd, const char *addr_port, int64_t data_len) {
  /* addr_port format: "host:port:data" — data starts after second colon */
  char host[256] = {0};
  uint16_t port = 0;
  const char *first_colon = addr_port ? strchr(addr_port, ':') : NULL;
  if (first_colon) {
    size_t hlen = (size_t)(first_colon - addr_port);
    if (hlen >= sizeof(host))
      hlen = sizeof(host) - 1;
    memcpy(host, addr_port, hlen);
    host[hlen] = '\0';
    iris_sandbox_require_network(host);
  } else {
    iris_sandbox_require_network_enabled();
  }
  if (!first_colon || first_colon - addr_port >= (ptrdiff_t)sizeof(host))
    return -1;
  char *end = NULL;
  long parsed = strtol(first_colon + 1, &end, 10);
  if (end == first_colon + 1 || *end != ':' || parsed < 0 || parsed > 65535)
    return -1;
  port = (uint16_t)parsed;
  const char *data = end + 1;
  size_t dlen = strlen(data);
  if (data_len > 0 && (uint64_t)data_len < dlen)
    dlen = (size_t)data_len;
  if (dlen > 65507)
    return -1;
  struct sockaddr_in dst = {0};
  dst.sin_family = AF_INET;
#ifdef _WIN32
  dst.sin_port = iris_bswap16(port);
  if (!iris_load_ws2() || p_inet_pton(AF_INET, host, &dst.sin_addr) != 1)
    return -1;
  return p_sendto((SOCKET)fd, data, (int)dlen, 0, (struct sockaddr *)&dst,
                  sizeof(dst)) == (int)dlen ? 0 : -1;
#else
  dst.sin_port = htons(port);
  if (inet_pton(AF_INET, host, &dst.sin_addr) != 1)
    return -1;
  return sendto((int)fd, data, dlen, 0, (struct sockaddr *)&dst,
                sizeof(dst)) == (ssize_t)dlen ? 0 : -1;
#endif
}

char *iris_udp_recv(int64_t fd) {
  iris_sandbox_require_network_enabled();
  char buf[65536];
  struct sockaddr_in src;
#ifdef _WIN32
  int slen = sizeof(src);
  int n = iris_load_ws2() ? p_recvfrom((SOCKET)fd, buf, sizeof(buf) - 1, 0,
                                       (struct sockaddr *)&src, &slen)
                          : -1;
#else
  socklen_t slen = sizeof(src);
  int n = recvfrom((int)fd, buf, sizeof(buf) - 1, 0, (struct sockaddr *)&src,
                   &slen);
#endif
  if (n < 0) {
    char *e = (char *)xmalloc(1);
    *e = '\0';
    return e;
  }
  buf[n] = '\0';
  char ip_buf[64];
#ifdef _WIN32
  p_inet_ntop(AF_INET, &src.sin_addr, ip_buf, sizeof(ip_buf));
  uint16_t port = iris_bswap16(src.sin_port);
#else
  inet_ntop(AF_INET, &src.sin_addr, ip_buf, sizeof(ip_buf));
  uint16_t port = ntohs(src.sin_port);
#endif
  size_t needed = strlen(ip_buf) + 6 + n + 2;
  char *result = (char *)xmalloc(needed);
  snprintf(result, needed, "%s:%d:%s", ip_buf, port, buf);
  return result;
}

void iris_udp_close(int64_t fd) {
  iris_sandbox_track_conn_close(fd);
#ifdef _WIN32
  if (iris_load_ws2())
    p_closesocket((SOCKET)fd);
#else
  close((int)fd);
#endif
}
#else
/* WASM: networking stubs */
static int64_t iris_udp_send_impl(int64_t fd, const char *addr_port, int64_t data_len) {
  iris_sandbox_require_network_enabled();
  (void)fd;
  (void)addr_port;
  (void)data_len;
  return -1;
}
char *iris_udp_recv(int64_t fd) {
  iris_sandbox_require_network_enabled();
  (void)fd;
  char *e = xmalloc(1);
  *e = '\0';
  return e;
}
void iris_udp_close(int64_t fd) {
  iris_sandbox_track_conn_close(fd);
  (void)fd;
}
#endif

/* Keep the C entry point and expose the two-argument IRIS operation separately. */
void iris_udp_send(int64_t fd, const char *addr_port, int64_t data_len) {
  (void)iris_udp_send_impl(fd, addr_port, data_len);
}

int64_t iris_udp_send_call(int64_t fd, const char *packet) {
  return iris_udp_send_impl(fd, packet, 0);
}

int64_t iris_udp_close_call(int64_t fd) {
  iris_udp_close(fd);
  return 0;
}

/* ======================================================================== */
/*  TCP Networking                                                          */
/* ======================================================================== */

#ifndef __IRIS_WASM_STUB
#ifdef _WIN32
static int wsa_initialized = 0;
static void ensure_wsa(void) {
  if (!wsa_initialized && iris_load_ws2()) {
    WSADATA wsa;
    p_WSAStartup(MAKEWORD(2, 2), &wsa);
    wsa_initialized = 1;
  }
}
#endif

#ifndef _WIN32
/* Writing to a connection whose other end is gone is an error to return, not a
 * SIGPIPE that ends the program: a flag of `send`, on macOS one per socket. */
#ifdef MSG_NOSIGNAL
#define IRIS_SEND_FLAGS MSG_NOSIGNAL
#else
#define IRIS_SEND_FLAGS 0
#endif
static void iris_no_sigpipe(int fd) {
#ifdef SO_NOSIGPIPE
  int on = 1;
  (void)setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, sizeof(on));
#else
  (void)fd;
#endif
}
#endif

static int64_t iris_tcp_connect_raw(const char *host, int64_t port);
int64_t iris_tcp_connect(const char *host, int64_t port) {
  iris_sandbox_require_conn_open(host);
  int64_t fd = iris_tcp_connect_raw(host, port);
  iris_sandbox_track_conn_open(fd);
  return fd;
}

static int64_t iris_tcp_connect_raw(const char *host, int64_t port) {
#ifdef _WIN32
  ensure_wsa();
  if (!iris_load_ws2())
    return -1;
  SOCKET s = p_socket(AF_INET, SOCK_STREAM, 0);
  if (s == INVALID_SOCKET)
    return -1;
  struct addrinfo hints = {0}, *res = NULL;
  hints.ai_family = AF_INET;
  hints.ai_socktype = SOCK_STREAM;
  char port_str[16];
  snprintf(port_str, sizeof(port_str), "%lld", (long long)port);
  if (p_getaddrinfo(host, port_str, &hints, &res) != 0) {
    p_closesocket(s);
    return -1;
  }
  if (p_connect(s, res->ai_addr, (int)res->ai_addrlen) != 0) {
    p_freeaddrinfo(res);
    p_closesocket(s);
    return -1;
  }
  p_freeaddrinfo(res);
  return (int64_t)s;
#else
  int s = socket(AF_INET, SOCK_STREAM, 0);
  if (s < 0)
    return -1;
  iris_no_sigpipe(s);
  struct addrinfo hints = {0}, *res = NULL;
  hints.ai_family = AF_INET;
  hints.ai_socktype = SOCK_STREAM;
  char port_str[16];
  snprintf(port_str, sizeof(port_str), "%lld", (long long)port);
  if (getaddrinfo(host, port_str, &hints, &res) != 0) {
    close(s);
    return -1;
  }
  if (connect(s, res->ai_addr, res->ai_addrlen) != 0) {
    freeaddrinfo(res);
    close(s);
    return -1;
  }
  freeaddrinfo(res);
  return (int64_t)s;
#endif
}

#ifndef INADDR_LOOPBACK
#define INADDR_LOOPBACK ((uint32_t)0x7f000001)
#endif

/* Listen on every interface (`address` INADDR_ANY) or on loopback only. */
static int64_t iris_tcp_listen_at_raw(uint32_t address, int64_t port);
static int64_t iris_tcp_listen_at(uint32_t address, int64_t port) {
  iris_sandbox_require_conn_open(address == INADDR_LOOPBACK ? "127.0.0.1"
                                                            : "0.0.0.0");
  int64_t fd = iris_tcp_listen_at_raw(address, port);
  iris_sandbox_track_conn_open(fd);
  return fd;
}

static int64_t iris_tcp_listen_at_raw(uint32_t address, int64_t port) {
#ifdef _WIN32
  ensure_wsa();
  if (!iris_load_ws2())
    return -1;
  SOCKET s = p_socket(AF_INET, SOCK_STREAM, 0);
  if (s == INVALID_SOCKET)
    return -1;
  /* Exclusive, not SO_REUSEADDR: on Windows SO_REUSEADDR lets a second
   * socket bind a port that is already listening, so two servers split one
   * port's connections between them. A busy port must fail to listen, as it
   * does on Unix and in the interpreter (Rust's TcpListener). */
  int opt = 1;
  p_setsockopt(s, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, (const char *)&opt,
               sizeof(opt));
  struct sockaddr_in addr = {0};
  addr.sin_family = AF_INET;
  addr.sin_addr.s_addr = iris_bswap32(address);
  addr.sin_port = iris_bswap16((uint16_t)port);
  if (p_bind(s, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
    p_closesocket(s);
    return -1;
  }
  if (p_listen(s, SOMAXCONN) != 0) {
    p_closesocket(s);
    return -1;
  }
  return (int64_t)s;
#else
  int s = socket(AF_INET, SOCK_STREAM, 0);
  if (s < 0)
    return -1;
  int opt = 1;
  setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &opt, sizeof(opt));
  struct sockaddr_in addr = {0};
  addr.sin_family = AF_INET;
  addr.sin_addr.s_addr = htonl(address);
  addr.sin_port = htons((uint16_t)port);
  if (bind(s, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
    close(s);
    return -1;
  }
  if (listen(s, SOMAXCONN) != 0) {
    close(s);
    return -1;
  }
  return (int64_t)s;
#endif
}

int64_t iris_tcp_listen(int64_t port) {
  return iris_tcp_listen_at(INADDR_ANY, port);
}

/* Reachable from this machine only (127.0.0.1). */
int64_t iris_tcp_listen_loopback(int64_t port) {
  return iris_tcp_listen_at(INADDR_LOOPBACK, port);
}

int64_t iris_tcp_accept(int64_t listener) {
  iris_sandbox_require_conn_open(NULL);
#ifdef _WIN32
  if (!iris_load_ws2())
    return -1;
  SOCKET c = p_accept((SOCKET)listener, NULL, NULL);
  int64_t fd = (c == INVALID_SOCKET) ? -1 : (int64_t)c;
#else
  int c = accept((int)listener, NULL, NULL);
  if (c >= 0)
    iris_no_sigpipe(c);
  int64_t fd = (c < 0) ? -1 : (int64_t)c;
#endif
  if (fd >= 0) {
    iris_sandbox_verify_accepted_peer(fd);
    iris_sandbox_track_conn_open(fd);
  }
  return fd;
}

char *iris_tcp_read(int64_t conn) {
  iris_sandbox_require_network_enabled();
  char buf[8192];
  int n;
#ifdef _WIN32
  n = iris_load_ws2() ? p_recv((SOCKET)conn, buf, sizeof(buf) - 1, 0) : -1;
#else
  n = recv((int)conn, buf, sizeof(buf) - 1, 0);
#endif
  if (n <= 0) {
    char *e = (char *)xmalloc(1);
    e[0] = '\0';
    return e;
  }
  buf[n] = '\0';
  char *result = (char *)xmalloc(n + 1);
  memcpy(result, buf, n + 1);
  return result;
}

static int64_t tcp_send_all(int64_t conn, const char *data, size_t len) {
  size_t sent = 0;
#ifdef _WIN32
  if (!iris_load_ws2())
    return -1;
#endif
  while (sent < len) {
#ifdef _WIN32
    size_t part = len - sent > 1 << 30 ? 1 << 30 : len - sent;
    int n = p_send((SOCKET)conn, data + sent, (int)part, 0);
#else
    ssize_t n = send((int)conn, data + sent, len - sent, IRIS_SEND_FLAGS);
    if (n < 0 && errno == EINTR)
      continue;
#endif
    if (n <= 0)
      return -1;
    sent += (size_t)n;
  }
  return (int64_t)sent;
}

void iris_tcp_write(int64_t conn, const char *data) {
  iris_sandbox_require_network_enabled();
  if (!data)
    return;
  (void)tcp_send_all(conn, data, strlen(data));
}

int64_t iris_tcp_set_timeout(int64_t conn, int64_t read_timeout_ms,
                             int64_t write_timeout_ms) {
  iris_sandbox_require_network_enabled();
  if (read_timeout_ms < 0 || write_timeout_ms < 0)
    return -1;
#ifdef _WIN32
  if (!iris_load_ws2())
    return -1;
  DWORD read_ms = (DWORD)read_timeout_ms;
  DWORD write_ms = (DWORD)write_timeout_ms;
  if (p_setsockopt((SOCKET)conn, SOL_SOCKET, SO_RCVTIMEO,
                   (const char *)&read_ms, sizeof(read_ms)) != 0)
    return -1;
  if (p_setsockopt((SOCKET)conn, SOL_SOCKET, SO_SNDTIMEO,
                   (const char *)&write_ms, sizeof(write_ms)) != 0)
    return -1;
#else
  struct timeval read_tv = {(time_t)(read_timeout_ms / 1000),
                            (suseconds_t)((read_timeout_ms % 1000) * 1000)};
  struct timeval write_tv = {(time_t)(write_timeout_ms / 1000),
                             (suseconds_t)((write_timeout_ms % 1000) * 1000)};
  if (setsockopt((int)conn, SOL_SOCKET, SO_RCVTIMEO, &read_tv,
                 sizeof(read_tv)) != 0)
    return -1;
  if (setsockopt((int)conn, SOL_SOCKET, SO_SNDTIMEO, &write_tv,
                 sizeof(write_tv)) != 0)
    return -1;
#endif
  return 0;
}

int64_t iris_tcp_write_all(int64_t conn, const char *data) {
  iris_sandbox_require_network_enabled();
  return data ? tcp_send_all(conn, data, strlen(data)) : -1;
}

int64_t iris_tcp_write_octets(int64_t conn, IrisList *data, int64_t count) {
  iris_sandbox_require_network_enabled();
  if (count < 0 || count > iris_list_len(data))
    return -1;
  // A ByteBuffer may contain NUL or non-UTF-8 frame headers.
  unsigned char chunk[4096];
  for (int64_t offset = 0; offset < count;) {
    size_t n = (size_t)(count - offset);
    if (n > sizeof(chunk))
      n = sizeof(chunk);
    for (size_t i = 0; i < n; ++i)
      chunk[i] = (unsigned char)iris_list_get_i64(data, offset + (int64_t)i);
    if (tcp_send_all(conn, (const char *)chunk, n) < 0)
      return -1;
    offset += (int64_t)n;
  }
  return count;
}

static int64_t tcp_recv_bounded(int64_t conn, char *buf, int64_t limit) {
#ifdef _WIN32
  return iris_load_ws2() ? p_recv((SOCKET)conn, buf, (int)limit, 0) : -1;
#else
  return recv((int)conn, buf, (size_t)limit, 0);
#endif
}

IrisList *iris_tcp_read_octets(int64_t conn, int64_t max_bytes) {
  iris_sandbox_require_network_enabled();
  IrisList *out = iris_list_new();
  if (max_bytes <= 0 || max_bytes > 16 * 1024 * 1024)
    return out;
  unsigned char *buf = malloc((size_t)max_bytes);
  if (!buf)
    return out;
  int64_t count = tcp_recv_bounded(conn, (char *)buf, max_bytes);
  for (int64_t i = 0; i < count; ++i)
    iris_list_push_i64(out, buf[i]);
  free(buf);
  return out;
}

char *iris_tcp_read_max(int64_t conn, int64_t max_bytes) {
  iris_sandbox_require_network_enabled();
  if (max_bytes <= 0 || max_bytes > 16 * 1024 * 1024) {
    char *empty = (char *)xmalloc(1);
    empty[0] = '\0';
    return empty;
  }
  char *result = (char *)xmalloc((size_t)max_bytes + 1);
  int64_t n = tcp_recv_bounded(conn, result, max_bytes);
  if (n <= 0) {
    result[0] = '\0';
    return result;
  }
  result[n] = '\0';
  return result;
}

int64_t iris_tcp_shutdown(int64_t conn) {
  iris_sandbox_require_network_enabled();
#ifdef _WIN32
  if (!iris_load_ws2())
    return -1;
  return p_shutdown((SOCKET)conn, SD_BOTH) == 0 ? 0 : -1;
#else
  return shutdown((int)conn, SHUT_RDWR) == 0 ? 0 : -1;
#endif
}

static void http_inbox_drop(int64_t conn);
void iris_tcp_close(int64_t conn) {
  iris_sandbox_track_conn_close(conn);
  http_inbox_drop(conn);
#ifdef _WIN32
  if (iris_load_ws2())
    p_closesocket((SOCKET)conn);
#else
  close((int)conn);
#endif
}
#else  /* __IRIS_WASM_STUB */
/* WASM P1: no TCP networking */
int64_t iris_tcp_connect(const char *host, int64_t port) {
  iris_sandbox_require_conn_open(host);
  (void)port;
  return -1;
}
int64_t iris_tcp_listen(int64_t port) {
  iris_sandbox_require_conn_open("0.0.0.0");
  (void)port;
  return -1;
}
int64_t iris_tcp_listen_loopback(int64_t port) {
  iris_sandbox_require_conn_open("127.0.0.1");
  (void)port;
  return -1;
}
int64_t iris_tcp_accept(int64_t listener) {
  iris_sandbox_require_conn_open(NULL);
  (void)listener;
  return -1;
}
char *iris_tcp_read(int64_t conn) {
  iris_sandbox_require_network_enabled();
  (void)conn;
  char *e = xmalloc(1);
  *e = '\0';
  return e;
}
void iris_tcp_write(int64_t conn, const char *data) {
  iris_sandbox_require_network_enabled();
  (void)conn;
  (void)data;
}
void iris_tcp_close(int64_t conn) {
  iris_sandbox_track_conn_close(conn);
  (void)conn;
}
int64_t iris_tcp_set_timeout(int64_t conn, int64_t read_timeout_ms,
                             int64_t write_timeout_ms) {
  iris_sandbox_require_network_enabled();
  (void)conn;
  (void)read_timeout_ms;
  (void)write_timeout_ms;
  return -1;
}
int64_t iris_tcp_write_all(int64_t conn, const char *data) {
  iris_sandbox_require_network_enabled();
  (void)conn;
  (void)data;
  return -1;
}
int64_t iris_tcp_write_octets(int64_t conn, IrisList *data, int64_t count) {
  iris_sandbox_require_network_enabled();
  (void)conn;
  (void)data;
  (void)count;
  return -1;
}
IrisList *iris_tcp_read_octets(int64_t conn, int64_t max_bytes) {
  iris_sandbox_require_network_enabled();
  (void)conn;
  (void)max_bytes;
  return iris_list_new();
}
char *iris_tcp_read_max(int64_t conn, int64_t max_bytes) {
  iris_sandbox_require_network_enabled();
  (void)conn;
  (void)max_bytes;
  char *e = xmalloc(1);
  *e = '\0';
  return e;
}
int64_t iris_tcp_shutdown(int64_t conn) {
  iris_sandbox_require_network_enabled();
  (void)conn;
  return -1;
}
#endif /* __IRIS_WASM_STUB */

/* ======================================================================== */
/*  HTTP (simple implementation using TCP sockets)                          */
/* ======================================================================== */

#ifndef __IRIS_WASM_STUB
/* An `http://` or `https://` URL (no scheme means http), without the
 * credentials and the fragment it may have: neither is sent. */
typedef struct {
  char *host;
  char *authority; /* the `Host` header: with a port that is not the default */
  char *path;
  int port;
  int tls;
} HttpUrl;

static char *http_text(const char *text, size_t len) {
  char *copy = (char *)xmalloc(len + 1);
  if (len)
    memcpy(copy, text, len);
  copy[len] = '\0';
  return copy;
}

/* The path of a request line, from the root. A space would end it early and a
 * request line is ASCII, so those bytes are sent percent-encoded. */
static char *http_path_text(const char *path, size_t len) {
  static const char digits[] = "0123456789ABCDEF";
  char *text = (char *)xmalloc(len * 3 + 2), *out = text;
  if (len == 0 || *path != '/')
    *out++ = '/';
  for (size_t i = 0; i < len; i++) {
    unsigned char c = (unsigned char)path[i];
    if (c == ' ' || c >= 0x80) {
      *out++ = '%';
      *out++ = digits[c >> 4];
      *out++ = digits[c & 15];
    } else {
      *out++ = (char)c;
    }
  }
  *out = '\0';
  return text;
}

static void http_url_free(HttpUrl *url) {
  xfree(url->host);
  xfree(url->authority);
  xfree(url->path);
}

/* 0 for a URL without a host, with a port that is none, or with a control
 * character: a line end in it would add lines to the request. */
static int http_parse_url(const char *text, HttpUrl *url) {
  memset(url, 0, sizeof(*url));
  if (!text)
    return 0;
  for (const unsigned char *c = (const unsigned char *)text; *c; c++)
    if (*c < 0x20 || *c == 0x7f)
      return 0;
  const char *start = text;
  if (strncmp(start, "https://", 8) == 0) {
    url->tls = 1;
    start += 8;
  } else if (strncmp(start, "http://", 7) == 0) {
    start += 7;
  }
  const char *path = start + strcspn(start, "/?#");
  size_t path_len = strcspn(path, "#");
  for (const char *c = start; c < path; c++)
    if (*c == '@')
      start = c + 1;
  const char *host = start, *host_end = path, *port = NULL;
  if (*start == '[') {
    host = start + 1;
    host_end = (const char *)memchr(start, ']', (size_t)(path - start));
    if (!host_end || (host_end + 1 < path && host_end[1] != ':'))
      return 0;
    if (host_end + 1 < path)
      port = host_end + 2;
  } else {
    const char *colon =
        (const char *)memchr(start, ':', (size_t)(path - start));
    if (colon) {
      host_end = colon;
      port = colon + 1;
    }
  }
  if (host == host_end)
    return 0;
  int standard = url->tls ? 443 : 80;
  url->port = standard;
  if (port && port < path) {
    int value = 0;
    for (; port < path; port++) {
      if (*port < '0' || *port > '9')
        return 0;
      value = value * 10 + (*port - '0');
      if (value > 65535)
        return 0;
    }
    if (value == 0)
      return 0;
    url->port = value;
  }
  url->host = http_text(host, (size_t)(host_end - host));
  size_t authority_cap = (size_t)(host_end - host) + 16;
  url->authority = (char *)xmalloc(authority_cap);
  const char *form = *start == '[' ? "[%s]" : "%s";
  int used = snprintf(url->authority, authority_cap, form, url->host);
  if (url->port != standard)
    snprintf(url->authority + used, authority_cap - (size_t)used, ":%d",
             url->port);
  url->path = http_path_text(path, path_len);
  return 1;
}

/* The longest head (first line and headers) read. */
#define HTTP_HEAD_MAX ((size_t)1 << 20)

/* Where the head of a message ends, after its empty line; 0 while it has not
 * ended. */
static size_t http_head_end(const char *msg, size_t len) {
  for (size_t i = 3; i < len; i++)
    if (msg[i] == '\n' && msg[i - 1] == '\r' && msg[i - 2] == '\n' &&
        msg[i - 3] == '\r')
      return i + 1;
  return 0;
}

static int http_same(const char *a, const char *b, size_t len) {
  for (size_t i = 0; i < len; i++)
    if (tolower((unsigned char)a[i]) != tolower((unsigned char)b[i]))
      return 0;
  return 1;
}

/* The value of the header `name`, without the blanks around it, or NULL. The
 * case of a header's name does not matter. */
static const char *http_header(const char *head, size_t len, const char *name,
                               size_t *value_len) {
  size_t name_len = strlen(name);
  for (size_t at = 0; at < len;) {
    const char *line = head + at;
    const char *end = (const char *)memchr(line, '\n', len - at);
    if (!end)
      end = head + len;
    at = (size_t)(end - head) + 1;
    if ((size_t)(end - line) <= name_len || line[name_len] != ':' ||
        !http_same(line, name, name_len))
      continue;
    const char *value = line + name_len + 1;
    while (value < end && (*value == ' ' || *value == '\t'))
      value++;
    while (end > value &&
           (end[-1] == ' ' || end[-1] == '\t' || end[-1] == '\r'))
      end--;
    *value_len = (size_t)(end - value);
    return value;
  }
  return NULL;
}

/* `Content-Length`: -1 when it is not given, -2 when it is not a length. */
static int64_t http_content_length(const char *head, size_t len) {
  size_t digits = 0;
  const char *value = http_header(head, len, "content-length", &digits);
  if (!value)
    return -1;
  if (digits == 0 || digits > 15)
    return -2;
  int64_t length = 0;
  for (size_t i = 0; i < digits; i++) {
    if (value[i] < '0' || value[i] > '9')
      return -2;
    length = length * 10 + (value[i] - '0');
  }
  return length;
}

/* Walks a body in chunks. 1 when its last chunk is there, with the length the
 * body has without them in `out_len` (`join` moves its bytes together); 0 when
 * more must come; -1 when these are no chunks. */
static int http_chunks(char *body, size_t len, int join, int closed,
                       size_t *out_len) {
  size_t at = 0, out = 0;
  for (;;) {
    size_t size = 0, digits = 0;
    for (; at < len && isxdigit((unsigned char)body[at]); at++) {
      int c = tolower((unsigned char)body[at]);
      if (++digits > 15)
        return -1;
      size = size * 16 + (size_t)(c <= '9' ? c - '0' : c - 'a' + 10);
    }
    if (at == len)
      return 0;
    if (digits == 0)
      return -1;
    /* What follows the size on its line is an extension. */
    const char *end = (const char *)memchr(body + at, '\n', len - at);
    if (!end)
      return 0;
    at = (size_t)(end - body) + 1;
    if (size == 0) {
      /* Trailer lines, then an empty one. */
      *out_len = out;
      for (;;) {
        end = (const char *)memchr(body + at, '\n', len - at);
        if (!end)
          return closed;
        size_t line = (size_t)(end - body) - at;
        if (line == 0 || (line == 1 && body[at] == '\r'))
          return 1;
        at += line + 1;
      }
    }
    if (len - at < size + 2)
      return 0;
    if (join)
      memmove(body + out, body + at, size);
    out += size;
    at += size;
    if (body[at] == '\r')
      at++;
    if (body[at] != '\n')
      return -1;
    at++;
  }
}

/* The status in the first line of a response, 0 when there is none. */
static int http_status_line(const char *head, size_t len) {
  if (len < 5 || memcmp(head, "HTTP/", 5) != 0)
    return 0;
  size_t at = 5;
  while (at < len && head[at] != ' ' && head[at] != '\r')
    at++;
  while (at < len && head[at] == ' ')
    at++;
  int status = 0;
  for (int i = 0; i < 3; i++, at++) {
    if (at >= len || head[at] < '0' || head[at] > '9')
      return 0;
    status = status * 10 + (head[at] - '0');
  }
  return status;
}

typedef struct {
  int64_t status;
  char *body;
  size_t len;
} HttpReply;

/* How a connection stands: more may come, the peer closed it, or it failed
 * (or nothing came in time). */
enum { HTTP_OPEN, HTTP_CLOSED, HTTP_FAILED };

/* Reads the `len` bytes of a response that have come so far. 1 when all of it
 * is there; 0 when more must come; -1 when it is no HTTP response or was cut
 * short. */
static int http_reply(char *msg, size_t len, int is_head, int state,
                      HttpReply *reply) {
  int more = state == HTTP_OPEN ? 0 : -1;
  for (;;) {
    size_t head = http_head_end(msg, len);
    if (!head)
      return len > HTTP_HEAD_MAX ? -1 : more;
    int status = http_status_line(msg, head);
    if (status == 0)
      return -1;
    reply->status = status;
    reply->body = msg + head;
    reply->len = 0;
    len -= head;
    if (status / 100 == 1 && status != 101) { /* the real one follows */
      msg += head;
      continue;
    }
    if (is_head || status == 101 || status == 204 || status == 304)
      return 1;
    size_t coding = 0;
    const char *how = http_header(msg, head, "transfer-encoding", &coding);
    if (how && coding >= 7 && http_same(how + coding - 7, "chunked", 7)) {
      int done = http_chunks(reply->body, len, 0, state != HTTP_OPEN,
                             &reply->len);
      if (done == 1)
        http_chunks(reply->body, len, 1, 1, &reply->len);
      return done == 0 ? more : done;
    }
    int64_t length = http_content_length(msg, head);
    if (length == -2)
      return -1;
    if (length >= 0) {
      reply->len = (size_t)length;
      return len >= (size_t)length ? 1 : more;
    }
    /* Without a length the body ends with the connection. */
    reply->len = len;
    return state == HTTP_CLOSED ? 1 : more;
  }
}

#ifdef _WIN32
static wchar_t *iris_utf8_to_wide(const char *text) {
  int count = MultiByteToWideChar(CP_UTF8, 0, text, -1, NULL, 0);
  if (count <= 0)
    return NULL;
  wchar_t *wide = (wchar_t *)xmalloc((size_t)count * sizeof(wchar_t));
  if (MultiByteToWideChar(CP_UTF8, 0, text, -1, wide, count) <= 0) {
    xfree(wide);
    return NULL;
  }
  return wide;
}

typedef HINTERNET(WINAPI *iris_fn_WinHttpOpen_t)(LPCWSTR, DWORD, LPCWSTR,
                                                 LPCWSTR, DWORD);
typedef BOOL(WINAPI *iris_fn_WinHttpSetTimeouts_t)(HINTERNET, int, int, int,
                                                   int);
typedef HINTERNET(WINAPI *iris_fn_WinHttpConnect_t)(HINTERNET, LPCWSTR,
                                                    INTERNET_PORT, DWORD);
typedef HINTERNET(WINAPI *iris_fn_WinHttpOpenRequest_t)(HINTERNET, LPCWSTR,
                                                        LPCWSTR, LPCWSTR,
                                                        LPCWSTR, LPCWSTR *,
                                                        DWORD);
typedef BOOL(WINAPI *iris_fn_WinHttpSetOption_t)(HINTERNET, DWORD, LPVOID,
                                                 DWORD);
typedef BOOL(WINAPI *iris_fn_WinHttpSendRequest_t)(HINTERNET, LPCWSTR, DWORD,
                                                   LPVOID, DWORD, DWORD,
                                                   DWORD_PTR);
typedef BOOL(WINAPI *iris_fn_WinHttpReceiveResponse_t)(HINTERNET, LPVOID);
typedef BOOL(WINAPI *iris_fn_WinHttpQueryHeaders_t)(HINTERNET, DWORD, LPCWSTR,
                                                    LPVOID, LPDWORD, LPDWORD);
typedef BOOL(WINAPI *iris_fn_WinHttpReadData_t)(HINTERNET, LPVOID, DWORD,
                                                LPDWORD);
typedef BOOL(WINAPI *iris_fn_WinHttpCloseHandle_t)(HINTERNET);

static pthread_mutex_t iris_winhttp_mu = PTHREAD_MUTEX_INITIALIZER;
static int iris_winhttp_state = 0; /* 0 = unloaded, 1 = ok, -1 = failed */
static iris_fn_WinHttpOpen_t p_WinHttpOpen = NULL;
static iris_fn_WinHttpSetTimeouts_t p_WinHttpSetTimeouts = NULL;
static iris_fn_WinHttpConnect_t p_WinHttpConnect = NULL;
static iris_fn_WinHttpOpenRequest_t p_WinHttpOpenRequest = NULL;
static iris_fn_WinHttpSetOption_t p_WinHttpSetOption = NULL;
static iris_fn_WinHttpSendRequest_t p_WinHttpSendRequest = NULL;
static iris_fn_WinHttpReceiveResponse_t p_WinHttpReceiveResponse = NULL;
static iris_fn_WinHttpQueryHeaders_t p_WinHttpQueryHeaders = NULL;
static iris_fn_WinHttpReadData_t p_WinHttpReadData = NULL;
static iris_fn_WinHttpCloseHandle_t p_WinHttpCloseHandle = NULL;

static int iris_load_winhttp(void) {
  pthread_mutex_lock(&iris_winhttp_mu);
  if (iris_winhttp_state != 0) {
    int ok = (iris_winhttp_state == 1);
    pthread_mutex_unlock(&iris_winhttp_mu);
    return ok;
  }
  HMODULE mod = LoadLibraryA("winhttp.dll");
  if (!mod) {
    iris_winhttp_state = -1;
    pthread_mutex_unlock(&iris_winhttp_mu);
    return 0;
  }
  p_WinHttpOpen =
      (iris_fn_WinHttpOpen_t)(void *)GetProcAddress(mod, "WinHttpOpen");
  p_WinHttpSetTimeouts = (iris_fn_WinHttpSetTimeouts_t)(void *)GetProcAddress(
      mod, "WinHttpSetTimeouts");
  p_WinHttpConnect =
      (iris_fn_WinHttpConnect_t)(void *)GetProcAddress(mod, "WinHttpConnect");
  p_WinHttpOpenRequest = (iris_fn_WinHttpOpenRequest_t)(void *)GetProcAddress(
      mod, "WinHttpOpenRequest");
  p_WinHttpSetOption = (iris_fn_WinHttpSetOption_t)(void *)GetProcAddress(
      mod, "WinHttpSetOption");
  p_WinHttpSendRequest = (iris_fn_WinHttpSendRequest_t)(void *)GetProcAddress(
      mod, "WinHttpSendRequest");
  p_WinHttpReceiveResponse =
      (iris_fn_WinHttpReceiveResponse_t)(void *)GetProcAddress(
          mod, "WinHttpReceiveResponse");
  p_WinHttpQueryHeaders = (iris_fn_WinHttpQueryHeaders_t)(void *)GetProcAddress(
      mod, "WinHttpQueryHeaders");
  p_WinHttpReadData =
      (iris_fn_WinHttpReadData_t)(void *)GetProcAddress(mod, "WinHttpReadData");
  p_WinHttpCloseHandle = (iris_fn_WinHttpCloseHandle_t)(void *)GetProcAddress(
      mod, "WinHttpCloseHandle");
  int ok = (p_WinHttpOpen && p_WinHttpSetTimeouts && p_WinHttpConnect &&
            p_WinHttpOpenRequest && p_WinHttpSetOption &&
            p_WinHttpSendRequest && p_WinHttpReceiveResponse &&
            p_WinHttpQueryHeaders && p_WinHttpReadData && p_WinHttpCloseHandle);
  iris_winhttp_state = ok ? 1 : -1;
  pthread_mutex_unlock(&iris_winhttp_mu);
  return ok;
}

static char *iris_winhttp_request(const char *method, const HttpUrl *url,
                                  const char *payload, const char *headers,
                                  int64_t timeout_ms) {
  iris_sandbox_require_network(url->host);
  wchar_t *host_w = iris_utf8_to_wide(url->host);
  wchar_t *path_w = iris_utf8_to_wide(url->path);
  wchar_t *method_w = iris_utf8_to_wide(method);
  /* WinHTTP adds the length itself. */
  size_t type_len = 0;
  int bare = !*payload &&
             (strcmp(method, "GET") == 0 || strcmp(method, "HEAD") == 0);
  const char *type =
      bare || http_header(headers, strlen(headers), "content-type", &type_len)
          ? ""
          : "Content-Type: application/json\r\n";
  size_t header_bytes = strlen(type) + strlen(headers) + 1;
  char *combined_headers = (char *)xmalloc(header_bytes);
  snprintf(combined_headers, header_bytes, "%s%s", type, headers);
  wchar_t *headers_w = iris_utf8_to_wide(combined_headers);
  if (!host_w || !path_w || !method_w || !headers_w || !iris_load_winhttp())
    goto fail_early;

  HINTERNET session =
      p_WinHttpOpen(L"IRIS/1.0", WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                    WINHTTP_NO_PROXY_NAME, WINHTTP_NO_PROXY_BYPASS, 0);
  HINTERNET connection = NULL;
  HINTERNET request = NULL;
  char *response = NULL;
  int succeeded = 0;
  if (!session)
    goto cleanup;
  int timeout = (int)timeout_ms;
  p_WinHttpSetTimeouts(session, timeout, timeout, timeout, timeout);
  connection = p_WinHttpConnect(session, host_w, (INTERNET_PORT)url->port, 0);
  if (!connection)
    goto cleanup;
  request = p_WinHttpOpenRequest(
      connection, method_w, path_w, NULL, WINHTTP_NO_REFERER,
      WINHTTP_DEFAULT_ACCEPT_TYPES, WINHTTP_FLAG_SECURE);
  if (!request)
    goto cleanup;
  /* A redirect may lead to a host the sandbox does not allow: with rules for
   * hosts the caller gets the redirect itself. */
  if (iris_sandbox_has_host_rules()) {
    DWORD never = 0; /* WINHTTP_OPTION_REDIRECT_POLICY_NEVER */
    p_WinHttpSetOption(request, 88 /* WINHTTP_OPTION_REDIRECT_POLICY */, &never,
                       sizeof(never));
  }
#ifdef WINHTTP_OPTION_DECOMPRESSION
  {
    /* Advertise and decompress gzip only; some CDNs send raw RFC-1951 deflate
     * on "deflate" which causes WinHTTP decompression to yield empty reads. */
    DWORD decomp_flags = WINHTTP_DECOMPRESSION_FLAG_GZIP;
    p_WinHttpSetOption(request, WINHTTP_OPTION_DECOMPRESSION, &decomp_flags,
                       sizeof(decomp_flags));
  }
#endif

  DWORD payload_len = (DWORD)strlen(payload);
  if (!p_WinHttpSendRequest(request,
                            *combined_headers ? headers_w
                                              : WINHTTP_NO_ADDITIONAL_HEADERS,
                            (DWORD)-1L,
                            payload_len > 0 ? (LPVOID)payload
                                            : WINHTTP_NO_REQUEST_DATA,
                            payload_len, payload_len, 0))
    goto cleanup;
  if (!p_WinHttpReceiveResponse(request, NULL))
    goto cleanup;
  {
    DWORD status = 0;
    DWORD status_size = sizeof(status);
    if (p_WinHttpQueryHeaders(
            request, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            WINHTTP_HEADER_NAME_BY_INDEX, &status, &status_size,
            WINHTTP_NO_HEADER_INDEX)) {
      iris_http_status = (int64_t)status;
    }
  }

  size_t capacity = 32768;
  size_t length = 0;
  response = (char *)xmalloc(capacity);
  for (;;) {
    const DWORD chunk = 16384;
    if (length + chunk + 1 > 64 * 1024 * 1024)
      goto cleanup;
    while (length + chunk + 1 > capacity)
      capacity *= 2;
    response = (char *)xrealloc(response, capacity);
    DWORD received = 0;
    if (!p_WinHttpReadData(request, response + length, chunk, &received))
      goto cleanup;
    if (received == 0)
      break;
    length += received;
  }
  response[length] = '\0';
  succeeded = 1;

cleanup:
  if (request)
    p_WinHttpCloseHandle(request);
  if (connection)
    p_WinHttpCloseHandle(connection);
  if (session)
    p_WinHttpCloseHandle(session);
  xfree(host_w);
  xfree(path_w);
  xfree(method_w);
  xfree(headers_w);
  xfree(combined_headers);
  if (succeeded)
    return response;
  /* A response that began and did not end. */
  iris_http_status = iris_http_status > 0 ? -1 : 0;
  xfree(response);
  {
    char *empty = (char *)xmalloc(1);
    empty[0] = '\0';
    return empty;
  }

fail_early:
  xfree(host_w);
  xfree(path_w);
  xfree(method_w);
  xfree(headers_w);
  xfree(combined_headers);
  {
    char *empty = (char *)xmalloc(1);
    empty[0] = '\0';
    return empty;
  }
}
#endif

/* A client connection: a socket, and on it the libssl session of an https URL.
 * Windows has WinHTTP for those. */
typedef struct {
  int64_t fd;
  void *ssl;
  int (*ssl_read)(void *, void *, int);
  int (*ssl_write)(void *, const void *, int);
  int (*ssl_error)(const void *, int);
  int (*ssl_shutdown)(void *);
  void (*ssl_free)(void *);
} HttpConn;

#ifndef _WIN32
/* Starts TLS on the connection, with the system's libssl. The server must hold
 * a certificate for `host` that the system trusts. */
static int http_start_tls(HttpConn *conn, const char *host) {
  static const char *const names[] = {"libssl.so.3", "libssl.so.1.1",
                                      "libssl.so", "libssl.dylib", NULL};
  void *lib = NULL;
  for (int i = 0; names[i] && !lib; i++)
    lib = dlopen(names[i], RTLD_LAZY | RTLD_LOCAL);
  if (!lib)
    return 0;
  void *(*method)(void) = (void *(*)(void))dlsym(lib, "TLS_client_method");
  void *(*ctx_new)(void *) = (void *(*)(void *))dlsym(lib, "SSL_CTX_new");
  void (*ctx_free)(void *) = (void (*)(void *))dlsym(lib, "SSL_CTX_free");
  int (*ctx_paths)(void *) =
      (int (*)(void *))dlsym(lib, "SSL_CTX_set_default_verify_paths");
  void (*ctx_verify)(void *, int, void *) =
      (void (*)(void *, int, void *))dlsym(lib, "SSL_CTX_set_verify");
  void *(*ssl_new)(void *) = (void *(*)(void *))dlsym(lib, "SSL_new");
  int (*set_fd)(void *, int) = (int (*)(void *, int))dlsym(lib, "SSL_set_fd");
  int (*set_host)(void *, const char *) =
      (int (*)(void *, const char *))dlsym(lib, "SSL_set1_host");
  long (*ctrl)(void *, int, long, void *) =
      (long (*)(void *, int, long, void *))dlsym(lib, "SSL_ctrl");
  int (*start)(void *) = (int (*)(void *))dlsym(lib, "SSL_connect");
  conn->ssl_read = (int (*)(void *, void *, int))dlsym(lib, "SSL_read");
  conn->ssl_write =
      (int (*)(void *, const void *, int))dlsym(lib, "SSL_write");
  conn->ssl_error =
      (int (*)(const void *, int))dlsym(lib, "SSL_get_error");
  conn->ssl_shutdown = (int (*)(void *))dlsym(lib, "SSL_shutdown");
  conn->ssl_free = (void (*)(void *))dlsym(lib, "SSL_free");
  if (!method || !ctx_new || !ctx_free || !ctx_paths || !ctx_verify ||
      !ssl_new || !set_fd || !set_host || !ctrl || !start || !conn->ssl_read ||
      !conn->ssl_write || !conn->ssl_error || !conn->ssl_shutdown ||
      !conn->ssl_free)
    return 0;
  void *ctx = ctx_new(method());
  if (!ctx)
    return 0;
  ctx_paths(ctx);
  ctx_verify(ctx, 1 /* SSL_VERIFY_PEER */, NULL);
  void *ssl = ssl_new(ctx);
  ctx_free(ctx); /* the session keeps it */
  if (!ssl)
    return 0;
  /* 55, 0: SSL_CTRL_SET_TLSEXT_HOSTNAME, a host name */
  if (set_host(ssl, host) != 1 || set_fd(ssl, (int)conn->fd) != 1 ||
      ctrl(ssl, 55, 0, (void *)host) != 1 || start(ssl) != 1) {
    conn->ssl_free(ssl);
    return 0;
  }
  conn->ssl = ssl;
  return 1;
}
#endif

static int http_send(HttpConn *conn, const char *data, size_t len) {
  if (!conn->ssl)
    return tcp_send_all(conn->fd, data, len) >= 0;
  while (len > 0) {
    int sent =
        conn->ssl_write(conn->ssl, data, len > 1 << 20 ? 1 << 20 : (int)len);
    if (sent <= 0)
      return 0;
    data += sent;
    len -= (size_t)sent;
  }
  return 1;
}

/* How many bytes came: 0 when the peer closed the connection, -1 when it
 * failed or nothing came in time. */
static int64_t http_receive(HttpConn *conn, char *buf, size_t cap) {
  if (!conn->ssl)
    return tcp_recv_bounded(conn->fd, buf, (int64_t)cap);
  errno = 0;
  int got = conn->ssl_read(conn->ssl, buf, (int)cap);
  if (got > 0)
    return got;
  /* Many servers close without the TLS goodbye: errors 1 and 5 (SSL,
   * SYSCALL without an errno). A length says whether something is missing. */
  int error = conn->ssl_error(conn->ssl, got);
  return error == 6 || error == 1 || (error == 5 && errno == 0) ? 0 : -1;
}

static void http_close(HttpConn *conn) {
  if (conn->ssl) {
    conn->ssl_shutdown(conn->ssl);
    conn->ssl_free(conn->ssl);
  }
  iris_tcp_close(conn->fd);
}

/* The header lines the runtime adds for a request with a body: only the
 * methods that never have one go without. The caller's own `Content-Type`
 * goes before the default one. */
static void http_body_headers(const char *method, const char *headers,
                              size_t payload_len, char *out, size_t cap) {
  size_t len = 0;
  out[0] = '\0';
  if (payload_len == 0 &&
      (strcmp(method, "GET") == 0 || strcmp(method, "HEAD") == 0))
    return;
  snprintf(out, cap, "%sContent-Length: %zu\r\n",
           http_header(headers, strlen(headers), "content-type", &len)
               ? ""
               : "Content-Type: application/json\r\n",
           payload_len);
}

/* A response on its way. Once it is over, `msg` is its body ("" when there is
 * none) and `status` its status: 0 when none came, -1 when it was cut short. */
typedef struct HttpInbox {
  int64_t conn;
  int64_t status;
  char *msg;
  size_t len, cap;
  struct HttpInbox *next;
} HttpInbox;

static void http_inbox_room(HttpInbox *in) {
  if (in->cap - in->len > 8192)
    return;
  in->cap = in->cap ? in->cap * 2 : 16384;
  in->msg = (char *)xrealloc(in->msg, in->cap);
}

/* Takes in the `got` bytes that `http_receive` put behind the others. 1 when
 * the response is over. */
static int http_inbox_add(HttpInbox *in, int64_t got, int is_head) {
  const size_t limit = 64 * 1024 * 1024;
  if (got > 0)
    in->len += (size_t)got;
  int state = got > 0 && in->len <= limit ? HTTP_OPEN
              : got == 0                  ? HTTP_CLOSED
                                          : HTTP_FAILED;
  HttpReply reply = {0};
  int done = http_reply(in->msg, in->len, is_head, state, &reply);
  if (done == 0)
    return 0;
  if (done == 1) {
    in->status = reply.status;
  } else if (in->len >= 5 && memcmp(in->msg, "HTTP/", 5) == 0) {
    in->status = -1;
    reply.len = 0;
  } else {
    /* What a server that does not speak HTTP said. */
    reply.body = in->msg;
    reply.len = state == HTTP_CLOSED ? in->len : 0;
  }
  char *body = http_text(reply.body, reply.len);
  xfree(in->msg);
  in->msg = body;
  return 1;
}

/* The first line and the headers of a request, in a buffer to free. */
static char *http_request_head(const char *method, const HttpUrl *url,
                               const char *headers, size_t payload_len) {
  size_t cap = strlen(method) + strlen(url->path) + strlen(url->authority) +
               strlen(headers) + 256;
  char *head = (char *)xmalloc(cap);
  char own[96];
  http_body_headers(method, headers, payload_len, own, sizeof(own));
  snprintf(head, cap, "%s %s HTTP/1.1\r\nHost: %s\r\n%s%s"
                      "Connection: close\r\n\r\n",
           method, url->path, url->authority, own, headers);
  return head;
}

/* A method is one word. */
static int http_is_method(const char *method) {
  for (const unsigned char *c = (const unsigned char *)method; *c; c++)
    if (*c <= 0x20 || *c >= 0x7f)
      return 0;
  return *method != '\0';
}

/* Sends one request and gives the body of its response, "" when there is none.
 * `iris_http_status` tells what happened: the response's status, 0 when none
 * came, -1 when the response was cut short. */
static char *http_exchange(const char *method, const char *url_text,
                           const char *body, const char *headers,
                           int64_t timeout_ms) {
  iris_sandbox_require_url_network(url_text);
  iris_http_status = 0;
  method = method && *method ? method : "GET";
  body = body ? body : "";
  headers = headers ? headers : "";
  int64_t timeout =
      timeout_ms > 0 && timeout_ms <= INT32_MAX ? timeout_ms : 30000;
  HttpUrl url;
  if (!http_is_method(method) || !http_parse_url(url_text, &url))
    return http_text("", 0);
#ifdef _WIN32
  if (url.tls) {
    char *answer = iris_winhttp_request(method, &url, body, headers, timeout);
    http_url_free(&url);
    return answer;
  }
#endif
  HttpConn conn = {0};
  conn.fd = iris_tcp_connect(url.host, url.port);
  if (conn.fd < 0) {
    http_url_free(&url);
    return http_text("", 0);
  }
  (void)iris_tcp_set_timeout(conn.fd, timeout, timeout);
  int ready = 1;
#ifndef _WIN32
  if (url.tls)
    ready = http_start_tls(&conn, url.host);
#endif
  if (ready) {
    size_t payload_len = strlen(body);
    char *head = http_request_head(method, &url, headers, payload_len);
    ready = http_send(&conn, head, strlen(head)) &&
            http_send(&conn, body, payload_len);
    xfree(head);
  }
  http_url_free(&url);
  if (!ready) {
    http_close(&conn);
    return http_text("", 0);
  }

  HttpInbox in = {0};
  int64_t got;
  do {
    http_inbox_room(&in);
    got = http_receive(&conn, in.msg + in.len, in.cap - in.len - 1);
  } while (!http_inbox_add(&in, got, strcmp(method, "HEAD") == 0));
  http_close(&conn);
  iris_http_status = in.status;
  return in.msg;
}

char *iris_http_get(const char *url) {
  return http_exchange("GET", url, "", "", 0);
}

char *iris_http_post_json(const char *url, const char *json_body) {
  return http_exchange("POST", url, json_body, "", 0);
}

/* `http_post(url, body)`, as documented, with the content type the
 * interpreter sends. It took a third `content_type` that codegen never
 * passed, so the header was read from an unset register (#161). */
char *iris_http_post(const char *url, const char *body) {
  return http_exchange("POST", url, body, "", 0);
}

char *iris_http_request(const char *method, const char *url, const char *body) {
  return http_exchange(method, url, body, "", 0);
}

char *iris_http_request_headers(const char *method, const char *url,
                                const char *body, const char *headers,
                                int64_t timeout_ms) {
  return http_exchange(method, url, body, headers, timeout_ms);
}

int64_t iris_http_last_status(void) { return iris_http_status; }

int64_t iris_http_tls_available(void) {
#ifdef _WIN32
  return 1;
#else
  static int checked = 0;
  static int available = 0;
  if (!checked) {
    checked = 1;
    void *h1 = dlopen("libssl.so.3", RTLD_LAZY);
    if (!h1)
      h1 = dlopen("libssl.so.1.1", RTLD_LAZY);
    if (!h1)
      h1 = dlopen("libssl.dylib", RTLD_LAZY);
    if (!h1)
      h1 = dlopen("libcurl.so", RTLD_LAZY);
    if (!h1)
      h1 = dlopen("libcurl.dylib", RTLD_LAZY);
    if (h1) {
      available = 1;
      dlclose(h1);
    }
  }
  return available;
#endif
}
#else  /* __IRIS_WASM_STUB */
char *iris_http_get(const char *url) {
  iris_sandbox_require_url_network(url);
  (void)url;
  char *e = xmalloc(1);
  *e = '\0';
  return e;
}
static char *iris_http_post_typed(const char *url, const char *body,
                                  const char *content_type) {
  iris_sandbox_require_url_network(url);
  (void)url;
  (void)body;
  (void)content_type;
  char *e = xmalloc(1);
  *e = '\0';
  return e;
}
char *iris_http_post_json(const char *url, const char *json_body) {
  return iris_http_post_typed(url, json_body, "application/json");
}
/* `http_post(url, body)`, as documented, with the content type the
 * interpreter sends. It took a third `content_type` that codegen never
 * passed, so the header was read from an unset register (#161). */
char *iris_http_post(const char *url, const char *body) {
  return iris_http_post_typed(url, body, "application/json");
}
char *iris_http_request(const char *method, const char *url, const char *body) {
  iris_sandbox_require_url_network(url);
  (void)method;
  (void)url;
  (void)body;
  char *e = xmalloc(1);
  *e = '\0';
  return e;
}
char *iris_http_request_headers(const char *method, const char *url,
                                const char *body, const char *headers,
                                int64_t timeout_ms) {
  iris_sandbox_require_url_network(url);
  (void)method;
  (void)url;
  (void)body;
  (void)headers;
  (void)timeout_ms;
  char *e = xmalloc(1);
  *e = '\0';
  return e;
}
int64_t iris_http_last_status(void) { return 0; }
int64_t iris_http_tls_available(void) { return 0; }
#endif /* __IRIS_WASM_STUB */

/* ======================================================================== */
/*  JSON (minimal recursive descent parser + serializer)                    */
/* ======================================================================== */

/* JSON text is read by the rules of RFC 8259. A document that breaks them, is
 * nested 128 deep or holds a number no f64 can hold gives NULL, so a caller
 * sees "not JSON" and never the part before the mistake. */
typedef struct {
  const char *p;
  int depth;
} JsonIn;

static IrisVal *json_read_value(JsonIn *in);

static void json_skip_ws(JsonIn *in) {
  while (*in->p == ' ' || *in->p == '\t' || *in->p == '\n' || *in->p == '\r')
    in->p++;
}

/* Four hex digits as a number, or -1. Stops at the end of the text. */
static int32_t json_hex4(const char *p) {
  int32_t code = 0;
  for (int i = 0; i < 4; i++) {
    char c = p[i];
    int digit = c >= '0' && c <= '9'   ? c - '0'
                : c >= 'a' && c <= 'f' ? c - 'a' + 10
                : c >= 'A' && c <= 'F' ? c - 'A' + 10
                                       : -1;
    if (digit < 0)
      return -1;
    code = code * 16 + digit;
  }
  return code;
}

/* The text of the string that starts at in->p, or NULL. */
static char *json_read_string(JsonIn *in) {
  const char *p = in->p + 1;
  size_t cap = 64, len = 0;
  char *buf = (char *)xmalloc(cap);
  for (;;) {
    unsigned char c = (unsigned char)*p;
    if (c == '"') {
      buf[len] = '\0';
      in->p = p + 1;
      return buf;
    }
    if (c < 0x20) /* the text ends here, or a control character not escaped */
      goto bad;
    if (len + 5 > cap) {
      cap *= 2;
      buf = (char *)xrealloc(buf, cap);
    }
    if (c != '\\') {
      buf[len++] = (char)c;
      p++;
      continue;
    }
    switch (p[1]) {
    case '"':
    case '\\':
    case '/':
      buf[len++] = p[1];
      break;
    case 'b':
      buf[len++] = '\b';
      break;
    case 'f':
      buf[len++] = '\f';
      break;
    case 'n':
      buf[len++] = '\n';
      break;
    case 'r':
      buf[len++] = '\r';
      break;
    case 't':
      buf[len++] = '\t';
      break;
    case 'u': {
      int32_t code = json_hex4(p + 2);
      if (code < 0 || (code >= 0xDC00 && code <= 0xDFFF))
        goto bad;
      if (code >= 0xD800 && code <= 0xDBFF) {
        int32_t low = p[6] == '\\' && p[7] == 'u' ? json_hex4(p + 8) : -1;
        if (low < 0xDC00 || low > 0xDFFF)
          goto bad;
        code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
        p += 6;
      }
      if (code == 0) /* text cannot hold a zero byte */
        code = 0xFFFD;
      if (code < 0x80) {
        buf[len++] = (char)code;
      } else if (code < 0x800) {
        buf[len++] = (char)(0xC0 | (code >> 6));
        buf[len++] = (char)(0x80 | (code & 0x3F));
      } else if (code < 0x10000) {
        buf[len++] = (char)(0xE0 | (code >> 12));
        buf[len++] = (char)(0x80 | ((code >> 6) & 0x3F));
        buf[len++] = (char)(0x80 | (code & 0x3F));
      } else {
        buf[len++] = (char)(0xF0 | (code >> 18));
        buf[len++] = (char)(0x80 | ((code >> 12) & 0x3F));
        buf[len++] = (char)(0x80 | ((code >> 6) & 0x3F));
        buf[len++] = (char)(0x80 | (code & 0x3F));
      }
      p += 4;
      break;
    }
    default:
      goto bad;
    }
    p += 2;
  }
bad:
  xfree(buf);
  return NULL;
}

static int json_is_digit(char c) { return c >= '0' && c <= '9'; }

static IrisVal *json_read_number(JsonIn *in) {
  const char *start = in->p, *p = start;
  int whole = 1;
  if (*p == '-')
    p++;
  if (!json_is_digit(*p))
    return NULL;
  if (*p == '0')
    p++;
  else
    while (json_is_digit(*p))
      p++;
  if (*p == '.') {
    whole = 0;
    p++;
    if (!json_is_digit(*p))
      return NULL;
    while (json_is_digit(*p))
      p++;
  }
  if (*p == 'e' || *p == 'E') {
    whole = 0;
    p++;
    if (*p == '+' || *p == '-')
      p++;
    if (!json_is_digit(*p))
      return NULL;
    while (json_is_digit(*p))
      p++;
  }
  in->p = p;
  /* A whole number stays exact while i64 or u64 can hold it. -0 is the f64. */
  if (whole && !(start[0] == '-' && start[1] == '0')) {
    errno = 0;
    long long n = strtoll(start, NULL, 10);
    if (errno != ERANGE)
      return iris_box_i64((int64_t)n);
    if (*start != '-') {
      errno = 0;
      unsigned long long u = strtoull(start, NULL, 10);
      if (errno != ERANGE)
        return iris_box_u64((uint64_t)u);
    }
  }
  double x = strtod(start, NULL);
  return isfinite(x) ? iris_box_f64(x) : NULL;
}

static IrisVal *json_read_array(JsonIn *in) {
  in->p++; /* '[' */
  IrisVal *boxed = iris_box_list(iris_list_new());
  json_skip_ws(in);
  if (*in->p == ']') {
    in->p++;
    return boxed;
  }
  for (;;) {
    IrisVal *item = json_read_value(in);
    if (!item)
      break;
    iris_list_push((IrisList *)boxed->ptr, item);
    json_skip_ws(in);
    char c = *in->p;
    if (c != ',' && c != ']')
      break;
    in->p++;
    if (c == ']')
      return boxed;
  }
  iris_drop_box(boxed);
  return NULL;
}

static IrisVal *json_read_object(JsonIn *in) {
  in->p++; /* '{' */
  IrisVal *boxed = iris_box_map(iris_map_new());
  json_skip_ws(in);
  if (*in->p == '}') {
    in->p++;
    return boxed;
  }
  for (;;) {
    json_skip_ws(in);
    char *key = *in->p == '"' ? json_read_string(in) : NULL;
    if (!key)
      break;
    json_skip_ws(in);
    IrisVal *item = NULL;
    if (*in->p == ':') {
      in->p++;
      item = json_read_value(in);
    }
    if (item) {
      IrisVal *name = iris_box_str(key);
      iris_map_set((IrisMap *)boxed->ptr, name, item);
      iris_drop_box(name);
    }
    xfree(key);
    if (!item)
      break;
    json_skip_ws(in);
    char c = *in->p;
    if (c != ',' && c != '}')
      break;
    in->p++;
    if (c == '}')
      return boxed;
  }
  iris_drop_box(boxed);
  return NULL;
}

static IrisVal *json_read_value(JsonIn *in) {
  json_skip_ws(in);
  switch (*in->p) {
  case '"': {
    char *text = json_read_string(in);
    if (!text)
      return NULL;
    IrisVal *boxed = iris_box_str(text);
    xfree(text);
    return boxed;
  }
  case '{':
  case '[': {
    if (++in->depth >= 128)
      return NULL;
    IrisVal *boxed = *in->p == '{' ? json_read_object(in) : json_read_array(in);
    in->depth--;
    return boxed;
  }
  case 't':
    if (strncmp(in->p, "true", 4) != 0)
      return NULL;
    in->p += 4;
    return iris_box_bool(1);
  case 'f':
    if (strncmp(in->p, "false", 5) != 0)
      return NULL;
    in->p += 5;
    return iris_box_bool(0);
  case 'n':
    if (strncmp(in->p, "null", 4) != 0)
      return NULL;
    in->p += 4;
    return iris_box_option(iris_make_none());
  default:
    return json_read_number(in);
  }
}

/* The whole document, with nothing but blanks after it, or NULL. */
static IrisVal *json_read_document(const char *text) {
  JsonIn in = {text, 0};
  IrisVal *root = json_read_value(&in);
  json_skip_ws(&in);
  if (root && *in.p) {
    iris_drop_box(root);
    return NULL;
  }
  return root;
}

IrisVal *iris_json_parse(const char *str) {
  IrisVal *root = str ? json_read_document(str) : NULL;
  return root ? root : iris_box_str("");
}

/* Stringify helper — recursive */
static void json_stringify_val(IrisVal *v, char **out, size_t *len,
                               size_t *cap) {
#define JSON_APPEND(s)                                                         \
  do {                                                                         \
    size_t slen = strlen(s);                                                   \
    while (*len + slen + 1 > *cap) {                                           \
      *cap *= 2;                                                               \
      *out = (char *)xrealloc(*out, *cap);                                     \
    }                                                                          \
    memcpy(*out + *len, s, slen);                                              \
    *len += slen;                                                              \
  } while (0)
#define JSON_APPEND_CHAR(c)                                                    \
  do {                                                                         \
    if (*len + 2 > *cap) {                                                     \
      *cap *= 2;                                                               \
      *out = (char *)xrealloc(*out, *cap);                                     \
    }                                                                          \
    (*out)[(*len)++] = (c);                                                    \
  } while (0)

  if (!v) {
    JSON_APPEND("null");
    return;
  }
  switch (v->tag) {
  case IRIS_TAG_I64: {
    char buf[32];
    snprintf(buf, sizeof(buf), "%lld", (long long)v->i64);
    JSON_APPEND(buf);
    break;
  }
  case IRIS_TAG_U64: {
    char buf[32];
    snprintf(buf, sizeof(buf), "%llu", (unsigned long long)v->i64);
    JSON_APPEND(buf);
    break;
  }
  case IRIS_TAG_I32: {
    char buf[32];
    snprintf(buf, sizeof(buf), "%d", v->i32);
    JSON_APPEND(buf);
    break;
  }
  case IRIS_TAG_F64: {
    char buf[400];
    iris_format_float(v->f64, 0, buf, sizeof(buf));
    /* JSON has no infinity and no NaN. */
    JSON_APPEND(isfinite(v->f64) ? buf : "null");
    break;
  }
  case IRIS_TAG_F32: {
    char buf[400];
    iris_format_float((double)v->f32, 1, buf, sizeof(buf));
    /* JSON has no infinity and no NaN. */
    JSON_APPEND(isfinite(v->f32) ? buf : "null");
    break;
  }
  case IRIS_TAG_BOOL:
    JSON_APPEND(v->boolean ? "true" : "false");
    break;
  case IRIS_TAG_STR: {
    JSON_APPEND_CHAR('"');
    if (v->str) {
      for (const char *s = v->str; *s; s++) {
        switch (*s) {
        case '"':
          JSON_APPEND("\\\"");
          break;
        case '\\':
          JSON_APPEND("\\\\");
          break;
        case '\n':
          JSON_APPEND("\\n");
          break;
        case '\r':
          JSON_APPEND("\\r");
          break;
        case '\t':
          JSON_APPEND("\\t");
          break;
        case '\b':
          JSON_APPEND("\\b");
          break;
        case '\f':
          JSON_APPEND("\\f");
          break;
        default:
          if ((unsigned char)*s < 0x20) {
            char escaped[7];
            snprintf(escaped, sizeof(escaped), "\\u%04x", (unsigned int)(unsigned char)*s);
            JSON_APPEND(escaped);
          } else {
            JSON_APPEND_CHAR(*s);
          }
          break;
        }
      }
    }
    JSON_APPEND_CHAR('"');
    break;
  }
  case IRIS_TAG_LIST: {
    IrisList *l = (IrisList *)v->ptr;
    iris_list_ensure_boxed(l);
    JSON_APPEND_CHAR('[');
    if (l) {
      for (size_t i = 0; i < l->len; i++) {
        if (i > 0)
          JSON_APPEND_CHAR(',');
        json_stringify_val(l->data[i], out, len, cap);
      }
    }
    JSON_APPEND_CHAR(']');
    break;
  }
  case IRIS_TAG_MAP: {
    IrisMap *m = (IrisMap *)v->ptr;
    JSON_APPEND_CHAR('{');
    int first = 1;
    if (m) {
      size_t n;
      IrisMapEntry **sorted = map_sorted_entries(m, &n);
      for (size_t i = 0; i < n; i++) {
        IrisMapEntry *e = sorted[i];
        if (!first)
          JSON_APPEND_CHAR(',');
        first = 0;
        IrisVal key = {0};
        key.tag = IRIS_TAG_STR;
        key.str = e->key;
        json_stringify_val(&key, out, len, cap);
        JSON_APPEND_CHAR(':');
        json_stringify_val(iris_map_entry_val(e), out, len, cap);
      }
      free(sorted);
    }
    JSON_APPEND_CHAR('}');
    break;
  }
  case IRIS_TAG_OPTION: {
    IrisOption *opt = (IrisOption *)v->ptr;
    if (opt && opt->has_value)
      json_stringify_val(opt->value, out, len, cap);
    else
      JSON_APPEND("null");
    break;
  }
  case IRIS_TAG_RESULT: {
    IrisResult *res = (IrisResult *)v->ptr;
    if (res && res->is_ok) {
      JSON_APPEND("{\"ok\":");
      json_stringify_val(res->value, out, len, cap);
      JSON_APPEND_CHAR('}');
    } else {
      JSON_APPEND("{\"err\":");
      if (res)
        json_stringify_val(res->value, out, len, cap);
      else
        JSON_APPEND("null");
      JSON_APPEND_CHAR('}');
    }
    break;
  }
  case IRIS_TAG_TUPLE: {
    IrisList *t = (IrisList *)v->ptr;
    iris_list_ensure_boxed(t);
    JSON_APPEND_CHAR('[');
    if (t) {
      for (size_t i = 0; i < t->len; i++) {
        if (i > 0)
          JSON_APPEND_CHAR(',');
        json_stringify_val(t->data[i], out, len, cap);
      }
    }
    JSON_APPEND_CHAR(']');
    break;
  }
  case IRIS_TAG_STRUCT: {
    // Struct is stored as IrisList of field values.
    // Field names are not available at runtime; use numeric indices.
    IrisList *fields = (IrisList *)v->ptr;
    iris_list_ensure_boxed(fields);
    JSON_APPEND_CHAR('{');
    if (fields) {
      for (size_t i = 0; i < fields->len; i++) {
        if (i > 0)
          JSON_APPEND_CHAR(',');
        char idx_buf[32];
        snprintf(idx_buf, sizeof(idx_buf), "\"%zu\":", i);
        JSON_APPEND(idx_buf);
        json_stringify_val(fields->data[i], out, len, cap);
      }
    }
    JSON_APPEND_CHAR('}');
    break;
  }
  case IRIS_TAG_ENUM: {
    IrisEnum *e = (IrisEnum *)v->ptr;
    if (e) {
      char buf[64];
      snprintf(buf, sizeof(buf), "{\"tag\":%lld,\"fields\":[",
               (long long)e->tag);
      JSON_APPEND(buf);
      for (size_t i = 0; i < e->len; i++) {
        if (i > 0)
          JSON_APPEND_CHAR(',');
        json_stringify_val(e->fields[i], out, len, cap);
      }
      JSON_APPEND("]}");
    } else {
      JSON_APPEND("null");
    }
    break;
  }
  case IRIS_TAG_UNIT:
    JSON_APPEND("null");
    break;
  default:
    JSON_APPEND("null");
    break;
  }
#undef JSON_APPEND
#undef JSON_APPEND_CHAR
}

char *iris_json_stringify(IrisVal *val) {
  size_t cap = 256, len = 0;
  char *out = (char *)xmalloc(cap);
  json_stringify_val(val, &out, &len, &cap);
  out[len] = '\0';
  return out;
}

/* The value at a dotted path: text as it is, anything else as JSON. An empty
 * path is the whole document. "" when the text is not JSON or nothing is
 * there. */
char *iris_json_query(const char *json, const char *path) {
  IrisVal *root = json && path ? json_read_document(json) : NULL;
  IrisVal *current = root;
  const char *segment = path;
  int more = root && *path;
  while (more && current) {
    const char *dot = strchr(segment, '.');
    size_t length = dot ? (size_t)(dot - segment) : strlen(segment);
    IrisVal *found = NULL;
    if (current->tag == IRIS_TAG_MAP) {
      IrisMap *map = (IrisMap *)current->ptr;
      map_entries_of(map);
      for (size_t b = 0; map && b < map->n_buckets && !found; b++) {
        for (IrisMapEntry *e = map->buckets[b]; e && !found; e = e->next) {
          if (e->key && strncmp(e->key, segment, length) == 0 &&
              e->key[length] == '\0')
            found = iris_map_entry_val(e);
        }
      }
    } else if (current->tag == IRIS_TAG_LIST) {
      IrisList *list = (IrisList *)current->ptr;
      size_t index = 0, i = 0;
      while (i < length && json_is_digit(segment[i]) && index < list->len)
        index = index * 10 + (size_t)(segment[i++] - '0');
      if (length > 0 && i == length && index < list->len) {
        iris_list_ensure_boxed(list);
        found = list->data[index];
      }
    }
    current = found;
    more = dot != NULL;
    segment = dot ? dot + 1 : segment;
  }
  char *out = !current ? xstrdup("")
              : current->tag == IRIS_TAG_STR
                  ? xstrdup(current->str ? current->str : "")
                  : iris_json_stringify(current);
  iris_drop_box(root);
  return out;
}

/* ======================================================================== */
/*  Set collection (uses list with linear search — simple and correct)      */
/* ======================================================================== */

/* iris_val_equal already defined above */

IrisList *iris_set_new(void) { return iris_list_new(); }

void iris_set_add(IrisList *set, IrisVal *val) {
  if (!set || !val)
    return;
  iris_list_ensure_boxed(set);
  for (size_t i = 0; i < set->len; i++) {
    if (iris_val_equal(set->data[i], val))
      return; /* already present */
  }
  iris_list_push(set, val);
}

int iris_set_contains(IrisList *set, IrisVal *val) {
  if (!set || !val)
    return 0;
  iris_list_ensure_boxed(set);
  for (size_t i = 0; i < set->len; i++) {
    if (iris_val_equal(set->data[i], val))
      return 1;
  }
  return 0;
}

void iris_set_remove(IrisList *set, IrisVal *val) {
  if (!set || !val)
    return;
  iris_list_ensure_boxed(set);
  iris_tx_record_list(set);
  for (size_t i = 0; i < set->len; i++) {
    if (iris_val_equal(set->data[i], val)) {
      IrisVal *removed = set->data[i];
      /* Shift remaining elements */
      for (size_t j = i; j + 1 < set->len; j++)
        set->data[j] = set->data[j + 1];
      set->len--;
      if (removed && !iris_list_is_chunk_ptr(set, removed))
        iris_release(removed);
      return;
    }
  }
}

int64_t iris_set_len(IrisList *set) { return set ? (int64_t)set->len : 0; }

IrisList *iris_set_to_list(IrisList *set) {
  IrisList *out = iris_list_new();
  if (!set)
    return out;
  iris_list_ensure_boxed(set);
  for (size_t i = 0; i < set->len; i++)
    iris_list_push(out, set->data[i]);
  return out;
}

/* ======================================================================== */
/*  Regular expressions                                                     */
/* ======================================================================== */

/* `src/interp/regex.rs` is the same program in Rust: a change here belongs
 * there too.
 *
 * A pattern becomes a list of steps, and a search follows every way through
 * the steps at the same time, one character of the text after another. The
 * work is at most steps times characters, whatever the pattern. The ways are
 * kept in order of preference, so the match is the one a backtracking engine
 * finds: the leftmost, and there the first alternative, the longest
 * repetition for `*` and the shortest for `*?`.
 *
 * Offsets between steps are relative, so repeating a part of a pattern is
 * copying its steps. */

#define IRIS_RE_MOST_STEPS 50000
#define IRIS_RE_MOST_TIMES 1000
#define IRIS_RE_MOST_DEPTH 200
#define IRIS_RE_NO_LIMIT (-1)

typedef enum {
  IRIS_RE_CHAR,
  IRIS_RE_ANY,
  IRIS_RE_SET,   /* one of `b` ranges from `a` on */
  IRIS_RE_UNSET, /* none of them */
  IRIS_RE_FORK,  /* two ways on; the first is preferred */
  IRIS_RE_JUMP,
  IRIS_RE_START,
  IRIS_RE_END,
  IRIS_RE_EDGE,
  IRIS_RE_NO_EDGE,
  IRIS_RE_FOUND
} IrisReOp;

typedef struct {
  IrisReOp op;
  int64_t a, b;
} IrisReStep;

typedef struct {
  uint32_t low, high;
} IrisReRange;

typedef struct {
  const char *pattern, *at;
  int depth;
  /* What is wrong with the pattern; NULL while nothing is. */
  const char *wrong;
  char text[64];
  IrisReStep *steps;
  int64_t len, cap;
  IrisReRange *ranges;
  int64_t range_len, range_cap;
} IrisRegex;

static void *iris_re_alloc(void *old, size_t count, size_t size) {
  void *out = realloc(old, (count ? count : 1) * size);
  if (!out)
    iris_panic("out of memory for a regular expression");
  return out;
}

/* The character at `at` and its length in bytes: 0 at the end of the string.
 * A byte that is not UTF-8 counts as one character. */
static uint32_t iris_re_decode(const char *at, int *length) {
  const unsigned char *s = (const unsigned char *)at;
  if (s[0] < 0x80) {
    *length = s[0] != 0;
    return s[0];
  }
  int more = s[0] >= 0xF0 ? 3 : s[0] >= 0xE0 ? 2 : s[0] >= 0xC0 ? 1 : 0;
  uint32_t c = s[0] & (0x3Fu >> more);
  for (int i = 1; i <= more; i++) {
    if ((s[i] & 0xC0) != 0x80) {
      more = 0;
      break;
    }
    c = c << 6 | (s[i] & 0x3Fu);
  }
  *length = more + 1;
  return more ? c : 0x110000u + s[0];
}

static void iris_re_wrong(IrisRegex *re, const char *why) {
  if (!re->wrong)
    re->wrong = why;
}

static int iris_re_eat(IrisRegex *re, char c) {
  int there = *re->at == c;
  re->at += there;
  return there;
}

static uint32_t iris_re_take(IrisRegex *re) {
  int length;
  uint32_t c = iris_re_decode(re->at, &length);
  re->at += length;
  return c;
}

static void iris_re_room(IrisRegex *re, int64_t more) {
  if (re->len + more > IRIS_RE_MOST_STEPS) {
    iris_re_wrong(re, "it is too large");
  } else if (re->len + more > re->cap) {
    re->cap = (re->len + more) * 2;
    re->steps = iris_re_alloc(re->steps, (size_t)re->cap, sizeof *re->steps);
  }
}

static void iris_re_insert(IrisRegex *re, int64_t at, IrisReOp op, int64_t a,
                           int64_t b) {
  iris_re_room(re, 1);
  if (re->wrong)
    return;
  memmove(re->steps + at + 1, re->steps + at,
          (size_t)(re->len - at) * sizeof *re->steps);
  re->steps[at] = (IrisReStep){op, a, b};
  re->len++;
}

static void iris_re_emit(IrisRegex *re, IrisReOp op, int64_t a, int64_t b) {
  iris_re_insert(re, re->len, op, a, b);
}

static void iris_re_range(IrisRegex *re, uint32_t low, uint32_t high) {
  if (re->range_len == re->range_cap) {
    re->range_cap = re->range_cap * 2 + 8;
    re->ranges =
        iris_re_alloc(re->ranges, (size_t)re->range_cap, sizeof *re->ranges);
  }
  re->ranges[re->range_len++] = (IrisReRange){low, high};
}

/* What follows a `\`: 1 and a character, or 0 for a class such as `\d`, whose
 * ranges it adds. */
static int iris_re_escape(IrisRegex *re, uint32_t *c) {
  static const IrisReRange digit[] = {{48, 57}};
  static const IrisReRange word[] = {{48, 57}, {65, 90}, {95, 95}, {97, 122}};
  static const IrisReRange space[] = {{9, 13}, {32, 32}};
  if (!*re->at) {
    iris_re_wrong(re, "it ends in a `\\`");
    return 1;
  }
  *c = iris_re_take(re);
  const IrisReRange *ranges;
  int count;
  switch (*c) {
  case 'n':
    *c = 10;
    return 1;
  case 't':
    *c = 9;
    return 1;
  case 'r':
    *c = 13;
    return 1;
  case 'f':
    *c = 12;
    return 1;
  case 'v':
    *c = 11;
    return 1;
  case 'd':
  case 'D':
    ranges = digit;
    count = 1;
    break;
  case 'w':
  case 'W':
    ranges = word;
    count = 4;
    break;
  case 's':
  case 'S':
    ranges = space;
    count = 2;
    break;
  default:
    if (*c < 0x80 && isalnum((int)*c) && !re->wrong) {
      snprintf(re->text, sizeof re->text, "`\\%c` is not supported", (char)*c);
      re->wrong = re->text;
    }
    return 1;
  }
  if (*c >= 'a') {
    for (int i = 0; i < count; i++)
      iris_re_range(re, ranges[i].low, ranges[i].high);
    return 0;
  }
  uint32_t next = 0;
  for (int i = 0; i < count; i++) {
    iris_re_range(re, next, ranges[i].low - 1);
    next = ranges[i].high + 1;
  }
  iris_re_range(re, next, UINT32_MAX);
  return 0;
}

/* One character of a `[..]`: 1, or 0 for a class such as `\d`. */
static int iris_re_member(IrisRegex *re, uint32_t *c) {
  if (!*re->at) {
    iris_re_wrong(re, "a `[` is not closed");
    return 1;
  }
  *c = iris_re_take(re);
  return *c == '\\' ? iris_re_escape(re, c) : 1;
}

/* `[..]`, after its `[`. */
static void iris_re_class(IrisRegex *re) {
  int not = iris_re_eat(re, '^');
  int64_t first = re->range_len;
  int empty = 1;
  while (!re->wrong && (empty || *re->at != ']')) {
    uint32_t low = 0, high = 0;
    empty = 0;
    if (!iris_re_member(re, &low))
      continue;
    if (re->at[0] != '-' || re->at[1] == '\0' || re->at[1] == ']') {
      iris_re_range(re, low, low);
      continue;
    }
    re->at++;
    if (!iris_re_member(re, &high))
      iris_re_wrong(re, "a range in `[..]` needs a character on each side");
    else if (high < low)
      iris_re_wrong(re, "a range in `[..]` runs backwards");
    iris_re_range(re, low, high);
  }
  if (re->wrong)
    return;
  re->at++;
  iris_re_emit(re, not ? IRIS_RE_UNSET : IRIS_RE_SET, first,
               re->range_len - first);
}

static void iris_re_alternatives(IrisRegex *re);

/* One item; 0 for `^`, `$`, `\b` and `\B`, which nothing repeats. */
static int iris_re_item(IrisRegex *re) {
  uint32_t c = iris_re_take(re);
  switch (c) {
  case '(':
    if (iris_re_eat(re, '?') && !iris_re_eat(re, ':'))
      iris_re_wrong(re, "of the `(?` forms only `(?:..)` is supported");
    else if (re->depth == IRIS_RE_MOST_DEPTH)
      iris_re_wrong(re, "its groups are nested too deeply");
    if (re->wrong)
      return 1;
    re->depth++;
    iris_re_alternatives(re);
    re->depth--;
    if (!iris_re_eat(re, ')'))
      iris_re_wrong(re, "a `(` is not closed");
    return 1;
  case '[':
    iris_re_class(re);
    return 1;
  case '.':
    iris_re_emit(re, IRIS_RE_ANY, 0, 0);
    return 1;
  case '^':
    iris_re_emit(re, IRIS_RE_START, 0, 0);
    return 0;
  case '$':
    iris_re_emit(re, IRIS_RE_END, 0, 0);
    return 0;
  case '\\': {
    if (*re->at == 'b' || *re->at == 'B') {
      iris_re_emit(re, *re->at == 'b' ? IRIS_RE_EDGE : IRIS_RE_NO_EDGE, 0, 0);
      re->at++;
      return 0;
    }
    int64_t first = re->range_len;
    if (iris_re_escape(re, &c))
      iris_re_emit(re, IRIS_RE_CHAR, c, 0);
    else
      iris_re_emit(re, IRIS_RE_SET, first, re->range_len - first);
    return 1;
  }
  default:
    iris_re_emit(re, IRIS_RE_CHAR, c, 0);
    return 1;
  }
}

/* A number no greater than one more than the limit; -1 when there is none. */
static int iris_re_number(IrisRegex *re) {
  int value = -1;
  for (; *re->at >= '0' && *re->at <= '9'; re->at++) {
    value = (value < 0 ? 0 : value) * 10 + (*re->at - '0');
    if (value > IRIS_RE_MOST_TIMES)
      value = IRIS_RE_MOST_TIMES + 1;
  }
  return value;
}

/* `*`, `+`, `?`, `{n}`, `{n,}` or `{n,m}`: the least and the most times. A `{`
 * that starts none of these is a character. */
static int iris_re_times(IrisRegex *re, int *least, int *most) {
  *least = *re->at == '+';
  *most = *re->at == '?' ? 1 : IRIS_RE_NO_LIMIT;
  if (*re->at == '*' || *re->at == '+' || *re->at == '?') {
    re->at++;
    return 1;
  }
  const char *before = re->at;
  if (!iris_re_eat(re, '{'))
    return 0;
  int comma;
  *least = iris_re_number(re);
  comma = iris_re_eat(re, ',');
  *most = comma ? iris_re_number(re) : *least;
  if (!iris_re_eat(re, '}') || (*least < 0 && *most < 0)) {
    re->at = before;
    return 0;
  }
  if (*least < 0)
    iris_re_wrong(re, "write `{0,m}` for `{,m}`");
  else if (*least > IRIS_RE_MOST_TIMES || *most > IRIS_RE_MOST_TIMES)
    iris_re_wrong(re, "`{n,m}` repeats at most 1000 times");
  else if (*most >= 0 && *most < *least)
    iris_re_wrong(re, "`{n,m}` needs n to be at most m");
  return 1;
}

static void iris_re_fork(IrisRegex *re, int lazy, int64_t on, int64_t out) {
  iris_re_emit(re, IRIS_RE_FORK, lazy ? out : on, lazy ? on : out);
}

static void iris_re_copy(IrisRegex *re, const IrisReStep *part, int64_t len) {
  memcpy(re->steps + re->len, part, (size_t)len * sizeof *part);
  re->len += len;
}

/* One item and what repeats it. */
static void iris_re_repeated(IrisRegex *re) {
  static const char *nothing =
      "`*`, `+`, `?` or `{..}` has nothing to repeat";
  int least, most, ignored;
  if (iris_re_times(re, &least, &most))
    iris_re_wrong(re, nothing);
  if (re->wrong)
    return;
  int64_t start = re->len;
  int repeatable = iris_re_item(re);
  if (re->wrong || !iris_re_times(re, &least, &most))
    return;
  if (!repeatable)
    iris_re_wrong(re, nothing);
  int lazy = iris_re_eat(re, '?');
  if (iris_re_times(re, &ignored, &ignored))
    iris_re_wrong(re, nothing);
  if (re->wrong)
    return;

  int64_t length = re->len - start;
  int64_t copies = most >= 0 ? most : least > 0 ? least : 1;
  re->len = start;
  iris_re_room(re, copies * (length + 1) + 1);
  if (re->wrong)
    return;
  IrisReStep *part = iris_re_alloc(NULL, (size_t)length, sizeof *part);
  memcpy(part, re->steps + start, (size_t)length * sizeof *part);
  for (int i = 0; i < least; i++)
    iris_re_copy(re, part, length);
  if (most >= 0) {
    for (int64_t left = most - least; left >= 1; left--) {
      iris_re_fork(re, lazy, 1, left * (length + 1));
      iris_re_copy(re, part, length);
    }
  } else if (least > 0) {
    iris_re_fork(re, lazy, -length, 1);
  } else {
    iris_re_fork(re, lazy, 1, length + 2);
    iris_re_copy(re, part, length);
    iris_re_emit(re, IRIS_RE_JUMP, -length - 1, 0);
  }
  free(part);
}

/* `a|b|c`, up to a `)` or the end. */
static void iris_re_alternatives(IrisRegex *re) {
  /* The jumps to the end, each holding the one before it. */
  int64_t jump = -1;
  for (;;) {
    int64_t start = re->len;
    while (!re->wrong && *re->at && *re->at != '|' && *re->at != ')')
      iris_re_repeated(re);
    if (re->wrong || !iris_re_eat(re, '|'))
      break;
    iris_re_insert(re, start, IRIS_RE_FORK, 1, re->len - start + 2);
    iris_re_emit(re, IRIS_RE_JUMP, jump, 0);
    jump = re->len - 1;
  }
  while (!re->wrong && jump >= 0) {
    int64_t before = re->steps[jump].a;
    re->steps[jump].a = re->len - jump;
    jump = before;
  }
}

/* A pattern that is not valid stops the program. */
static void iris_re_compile(IrisRegex *re, const char *pattern) {
  memset(re, 0, sizeof *re);
  re->pattern = re->at = pattern;
  iris_re_alternatives(re);
  if (*re->at)
    iris_re_wrong(re, "a `)` has no `(`");
  iris_re_emit(re, IRIS_RE_FOUND, 0, 0);
  if (re->wrong) {
    char message[2048];
    snprintf(message, sizeof message,
             "the regular expression `%s` is not valid: %s", pattern,
             re->wrong);
    iris_panic(message);
  }
}

/* ---- Long texts ------------------------------------------------------
 *
 * In a long text the same few lists of ways come again and again. A table
 * remembers each list as a state, and which one a character leads to; it is
 * filled in while the search runs. Then a character costs one look into the
 * table.
 *
 * One table finds where the first match ends. A second one, of the same steps
 * followed backwards, finds the earliest place from which that end is reached:
 * where the match starts.
 *
 * A state has no position, so patterns with `^`, `$`, `\b` or `\B` do not use
 * this, nor do large ones, nor texts that are not UTF-8. When a table would get
 * too large, the search goes on without it. The answers are the same. */

#define IRIS_RE_TABLE_STEPS 256
#define IRIS_RE_TABLE_STATES 1000
#define IRIS_RE_TABLE_CLASSES 64
#define IRIS_RE_TABLE_WORK 20000000 /* steps looked at to make states */
#define IRIS_RE_TABLE_TEXT 200      /* characters before it pays */
#define IRIS_RE_SKIPS 3

typedef struct {
  uint64_t bits[IRIS_RE_TABLE_STEPS / 64];
} IrisReSet;

typedef struct {
  /* Steps that take a character, best first, up to the end of a match. */
  int16_t *steps;
  int32_t len;
  uint8_t found; /* a match has ended here or before: no new ways start */
  uint8_t ends;  /* here */
} IrisReForward;

/* Per state a row: for each class the row that it leads to, and behind them the
 * number of the state. The lowest bit is set when the search has to look closer
 * there; alone, it stands for a row that is still to make. */
typedef uintptr_t IrisReCell;
#define RE_LOOK ((IrisReCell)1)
#define RE_ROW(cell) ((IrisReCell *)((cell) & ~RE_LOOK))
typedef struct {
  IrisReCell **rows;
  int32_t len, cap;
} IrisReRows;

typedef struct {
  int classes, steps;
  uint8_t class_of[256]; /* of an ASCII character; for others, and for the zero
                            at the end of the text, `classes`: a column that is
                            never filled in */
  uint32_t starts[IRIS_RE_TABLE_CLASSES]; /* the first character of each */
  IrisReSet takes[IRIS_RE_TABLE_CLASSES]; /* the steps that take one */
  IrisReSet after[IRIS_RE_TABLE_STEPS + 1]; /* what a step leads to; the last:
                                               what the pattern begins with */
  IrisReForward *forward;
  IrisReSet *backward;
  IrisReRows ends, begins;
  int32_t found_step;
  int64_t work;
  /* The ASCII characters that a match can begin with, if they are few. */
  int skips;
  unsigned char skip[IRIS_RE_SKIPS];
} IrisReTable;

static int set_has(const IrisReSet *set, int64_t i) {
  return (int)(set->bits[i / 64] >> (i % 64) & 1);
}
static void set_add(IrisReSet *set, int64_t i) {
  set->bits[i / 64] |= UINT64_C(1) << (i % 64);
}
static int sets_meet(const IrisReSet *a, const IrisReSet *b) {
  uint64_t both = 0;
  for (size_t i = 0; i < sizeof a->bits / sizeof *a->bits; i++)
    both |= a->bits[i] & b->bits[i];
  return both != 0;
}

static int re_class(const IrisReTable *t, uint32_t c) {
  int low = 0, high = t->classes - 1;
  while (low < high) {
    int mid = (low + high + 1) / 2;
    if (t->starts[mid] <= c)
      low = mid;
    else
      high = mid - 1;
  }
  return low;
}

static int re_compare_u32(const void *a, const void *b) {
  uint32_t x = *(const uint32_t *)a, y = *(const uint32_t *)b;
  return (x > y) - (x < y);
}

/* A new row, all of it still to make; NULL when there are too many. */
static IrisReCell *re_new_row(const IrisReTable *t, IrisReRows *all) {
  if (all->len == IRIS_RE_TABLE_STATES)
    return NULL;
  if (all->len == all->cap) {
    all->cap = all->cap * 2 + 8;
    all->rows = iris_re_alloc(all->rows, (size_t)all->cap, sizeof *all->rows);
  }
  int width = t->classes + 1;
  IrisReCell *row = iris_re_alloc(NULL, (size_t)width + 1, sizeof *row);
  for (int k = 0; k < width; k++)
    row[k] = RE_LOOK;
  row[width] = (IrisReCell)all->len;
  all->rows[all->len++] = row;
  return row;
}

static void re_table_free(IrisReTable *t) {
  if (!t)
    return;
  for (int32_t i = 0; i < t->ends.len; i++) {
    free(t->forward[i].steps);
    free(t->ends.rows[i]);
  }
  for (int32_t i = 0; i < t->begins.len; i++)
    free(t->begins.rows[i]);
  free(t->forward);
  free(t->backward);
  free(t->ends.rows);
  free(t->begins.rows);
  free(t);
}

/* A way through the steps: where it is, and where in the text it began. */
typedef struct {
  int64_t step, start;
} IrisReWay;

typedef struct {
  IrisRegex re;
  const char *text;
  int64_t text_len;
  /* The ways at this character and at the next, best first. */
  IrisReWay *ways, *next;
  int64_t way_len, next_len;
  /* Per step, the last round that reached it: a later way to the same step can
   * only do what the earlier one does. */
  uint64_t *reached;
  uint64_t round;
  int64_t *pending;
  IrisReTable *table; /* or NULL */
  int unchecked; /* nobody has looked yet whether the text is UTF-8 */
} IrisReSearch;

static void re_table_open(IrisReSearch *s);

/* The table is for text that is UTF-8. */
static void re_check_text(IrisReSearch *s) {
  s->unchecked = 0;
  if (s->table &&
      !bytes_are_text((const unsigned char *)s->text, (size_t)s->text_len)) {
    re_table_free(s->table);
    s->table = NULL;
  }
}

/* Without a look at the text: it may be long, and known already. */
static void iris_re_open_part(IrisReSearch *s, const char *pattern,
                              const char *text, int64_t text_len) {
  memset(s, 0, sizeof *s);
  s->unchecked = 1;
  iris_re_compile(&s->re, pattern);
  s->text = text;
  s->text_len = text_len;
  size_t steps = (size_t)s->re.len;
  s->ways = iris_re_alloc(NULL, steps, sizeof *s->ways);
  s->next = iris_re_alloc(NULL, steps, sizeof *s->next);
  s->pending = iris_re_alloc(NULL, steps * 2 + 1, sizeof *s->pending);
  s->reached = iris_re_alloc(NULL, steps, sizeof *s->reached);
  memset(s->reached, 0, steps * sizeof *s->reached);
  if (s->text_len >= IRIS_RE_TABLE_TEXT)
    re_table_open(s);
}

static void iris_re_open(IrisReSearch *s, const char *pattern,
                         const char *text) {
  iris_re_open_part(s, pattern, text, (int64_t)strlen(text));
  re_check_text(s);
}

static void iris_re_close(IrisReSearch *s) {
  free(s->re.steps);
  free(s->re.ranges);
  free(s->ways);
  free(s->next);
  free(s->pending);
  free(s->reached);
  re_table_free(s->table);
}

static int iris_re_word(const IrisReSearch *s, int64_t at) {
  unsigned char c = (unsigned char)s->text[at];
  return c < 0x80 && (isalnum(c) || c == '_');
}

static int iris_re_edge(const IrisReSearch *s, int64_t at) {
  return (at > 0 && iris_re_word(s, at - 1)) != iris_re_word(s, at);
}

static int iris_re_accepts(const IrisReSearch *s, const IrisReStep *step,
                           uint32_t c) {
  if (step->op == IRIS_RE_CHAR)
    return c == (uint32_t)step->a;
  if (step->op == IRIS_RE_ANY)
    return 1;
  int inside = 0;
  for (int64_t i = 0; i < step->b && !inside; i++) {
    IrisReRange range = s->re.ranges[step->a + i];
    inside = range.low <= c && c <= range.high;
  }
  return inside == (step->op == IRIS_RE_SET);
}

/* Adds the ways from `step` to the steps that take a character. */
static void iris_re_follow(IrisReSearch *s, IrisReWay *ways, int64_t *len,
                           int64_t step, int64_t start, int64_t at) {
  int64_t pending = 0;
  s->pending[pending++] = step;
  while (pending > 0) {
    step = s->pending[--pending];
    if (s->reached[step] == s->round)
      continue;
    s->reached[step] = s->round;
    const IrisReStep *this = &s->re.steps[step];
    int on = 0;
    switch (this->op) {
    case IRIS_RE_JUMP:
      s->pending[pending++] = step + this->a;
      break;
    case IRIS_RE_FORK:
      s->pending[pending++] = step + this->b;
      s->pending[pending++] = step + this->a;
      break;
    case IRIS_RE_START:
      on = at == 0;
      break;
    case IRIS_RE_END:
      on = at == s->text_len;
      break;
    case IRIS_RE_EDGE:
      on = iris_re_edge(s, at);
      break;
    case IRIS_RE_NO_EDGE:
      on = !iris_re_edge(s, at);
      break;
    default:
      ways[(*len)++] = (IrisReWay){step, start};
    }
    if (on)
      s->pending[pending++] = step + 1;
  }
}

/* The table's first states, or none if the pattern or the text is not fit for
 * one. */
static void re_table_open(IrisReSearch *s) {
  const IrisRegex *re = &s->re;
  if (re->len > IRIS_RE_TABLE_STEPS)
    return;
  uint32_t edges[2 * IRIS_RE_TABLE_CLASSES + 2];
  int count = 0;
  edges[count++] = 0;
  for (int64_t i = 0; i < re->len; i++) {
    const IrisReStep *step = &re->steps[i];
    if (step->op == IRIS_RE_START || step->op == IRIS_RE_END ||
        step->op == IRIS_RE_EDGE || step->op == IRIS_RE_NO_EDGE)
      return;
    int64_t ranges = step->op == IRIS_RE_CHAR ? 1
                     : step->op == IRIS_RE_SET || step->op == IRIS_RE_UNSET
                         ? step->b
                         : 0;
    for (int64_t r = 0; r < ranges; r++) {
      IrisReRange range = {(uint32_t)step->a, (uint32_t)step->a};
      if (step->op != IRIS_RE_CHAR)
        range = re->ranges[step->a + r];
      uint32_t both[2] = {range.low,
                          range.high == UINT32_MAX ? 0 : range.high + 1};
      for (int e = 0; e < 2; e++) {
        int known = 0;
        for (int k = 0; k < count && !known; k++)
          known = edges[k] == both[e];
        if (!known && count == IRIS_RE_TABLE_CLASSES)
          return;
        if (!known)
          edges[count++] = both[e];
      }
    }
  }
  qsort(edges, (size_t)count, sizeof *edges, re_compare_u32);

  IrisReTable *t = iris_re_alloc(NULL, 1, sizeof *t);
  memset(t, 0, sizeof *t);
  t->classes = count;
  t->steps = (int)re->len;
  t->found_step = (int32_t)re->len - 1;
  memcpy(t->starts, edges, (size_t)count * sizeof *edges);
  memset(t->class_of, count, sizeof t->class_of);
  for (int c = 1; c < 128; c++)
    t->class_of[c] = (uint8_t)re_class(t, (uint32_t)c);
  IrisReWay *ways = s->ways;
  for (int64_t i = 0; i <= re->len; i++) {
    const IrisReStep *step = i < re->len ? &re->steps[i] : NULL;
    int taking = step && step->op <= IRIS_RE_UNSET;
    if (step && !taking)
      continue;
    for (int k = 0; taking && k < count; k++)
      if (iris_re_accepts(s, step, t->starts[k]))
        set_add(&t->takes[k], i);
    int64_t len = 0;
    s->round++;
    iris_re_follow(s, ways, &len, step ? i + 1 : 0, 0, 0);
    for (int64_t w = 0; w < len; w++)
      set_add(&t->after[step ? i : IRIS_RE_TABLE_STEPS], ways[w].step);
  }
  s->table = t;
}

/* The row of the state with these ways, a new one if need be; NULL when there
 * are too many. The first state is apart: in it no way is left from before. */
static IrisReCell *re_forward_state(IrisReTable *t, const IrisReWay *ways,
                                    int64_t len, int found) {
  int ends = 0;
  for (int64_t i = 0; i < len && !ends; i++)
    if (ways[i].step == t->found_step) {
      ends = 1;
      len = i + 1;
    }
  t->work += t->ends.len + len;
  for (int32_t i = 1; i < t->ends.len; i++) {
    const IrisReForward *f = &t->forward[i];
    int same = f->len == len && f->found == found;
    for (int64_t w = 0; w < len && same; w++)
      same = f->steps[w] == ways[w].step;
    if (same)
      return t->ends.rows[i];
  }
  IrisReCell *row = re_new_row(t, &t->ends);
  if (!row)
    return NULL;
  t->forward = iris_re_alloc(t->forward, (size_t)t->ends.cap, sizeof *t->forward);
  IrisReForward *f = &t->forward[t->ends.len - 1];
  f->steps = iris_re_alloc(NULL, (size_t)len, sizeof *f->steps);
  for (int64_t w = 0; w < len; w++)
    f->steps[w] = (int16_t)ways[w].step;
  f->len = (int32_t)len;
  f->found = (uint8_t)found;
  f->ends = (uint8_t)ends;
  return row;
}

/* Finds out where class `k` leads from `row`; 0 when the table is full. */
static IrisReCell re_forward_make(IrisReSearch *s, IrisReCell *row, int k) {
  IrisReTable *t = s->table;
  IrisReForward f = t->forward[row[t->classes + 1]];
  int found = f.found || f.ends;
  int64_t len = 0;
  s->round++;
  for (int32_t i = 0; i < f.len; i++)
    if (set_has(&t->takes[k], f.steps[i]))
      iris_re_follow(s, s->next, &len, f.steps[i] + 1, 0, 0);
  int fresh = !found && len == 0;
  if (!found)
    iris_re_follow(s, s->next, &len, 0, 0, 0);
  t->work += t->steps + f.len;
  IrisReCell *to =
      fresh ? t->ends.rows[0] : re_forward_state(t, s->next, len, found);
  if (!to || t->work > IRIS_RE_TABLE_WORK)
    return 0;
  const IrisReForward *g = &t->forward[to[t->classes + 1]];
  return row[k] = (IrisReCell)to | (g->ends || g->len == 0 ? RE_LOOK : 0);
}

static IrisReCell *re_backward_state(IrisReTable *t, const IrisReSet *set) {
  t->work += t->begins.len;
  for (int32_t i = 0; i < t->begins.len; i++)
    if (memcmp(&t->backward[i], set, sizeof *set) == 0)
      return t->begins.rows[i];
  IrisReCell *row = re_new_row(t, &t->begins);
  if (!row)
    return NULL;
  t->backward =
      iris_re_alloc(t->backward, (size_t)t->begins.cap, sizeof *t->backward);
  t->backward[t->begins.len - 1] = *set;
  return row;
}

static int set_empty(const IrisReSet *set) {
  uint64_t any = 0;
  for (size_t i = 0; i < sizeof set->bits / sizeof *set->bits; i++)
    any |= set->bits[i];
  return any == 0;
}

/* The same, one character back. */
static IrisReCell re_backward_make(IrisReTable *t, IrisReCell *row, int k) {
  const IrisReSet now = t->backward[row[t->classes + 1]];
  IrisReSet before;
  memset(&before, 0, sizeof before);
  for (int i = 0; i < t->steps; i++)
    if (set_has(&t->takes[k], i) && sets_meet(&t->after[i], &now))
      set_add(&before, i);
  t->work += t->steps;
  IrisReCell *to = re_backward_state(t, &before);
  if (!to || t->work > IRIS_RE_TABLE_WORK)
    return 0;
  int look = set_empty(&before) ||
             sets_meet(&before, &t->after[IRIS_RE_TABLE_STEPS]);
  return row[k] = (IrisReCell)to | (look ? RE_LOOK : 0);
}

/* The first states, and what a match can begin with. 0 when there is no room. */
static int re_table_start(IrisReSearch *s) {
  IrisReTable *t = s->table;
  int64_t len = 0;
  s->round++;
  iris_re_follow(s, s->next, &len, 0, 0, 0);
  IrisReSet last;
  memset(&last, 0, sizeof last);
  set_add(&last, t->found_step);
  IrisReCell *first = re_forward_state(t, s->next, len, 0);
  if (!first || !re_backward_state(t, &last))
    return 0;
  if (t->forward[0].ends || s->text_len < 4096)
    return 1;
  int skips = 0;
  for (int c = 1; c < 128; c++) {
    int k = t->class_of[c];
    IrisReCell to = first[k] != RE_LOOK ? first[k] : re_forward_make(s, first, k);
    if (!to)
      return 0;
    if (to != (IrisReCell)first && skips++ < IRIS_RE_SKIPS)
      t->skip[skips - 1] = (unsigned char)c;
  }
  if (skips > 0 && skips <= IRIS_RE_SKIPS) {
    for (int i = skips; i < IRIS_RE_SKIPS; i++)
      t->skip[i] = t->skip[0];
    t->skips = skips;
  }
  return 1;
}

/* On from `at` to where a match can begin, or a little before that; not much
 * farther than `limit`. */
static int64_t re_skip(const IrisReSearch *s, int64_t at, int64_t limit) {
  const unsigned char *text = (const unsigned char *)s->text;
  const unsigned char a = s->table->skip[0], b = s->table->skip[1],
                      c = s->table->skip[2];
  if (limit > s->text_len - 16)
    limit = s->text_len - 16;
  for (; at <= limit; at += 16) {
    unsigned char stop = 0;
    for (int i = 0; i < 16; i++) {
      unsigned char this = text[at + i];
      stop |= (unsigned char)((this == a) | (this == b) | (this == c) |
                              (this >> 7));
    }
    if (stop)
      break;
  }
  return at;
}

/* The character before `at`, in a text that is UTF-8. */
static uint32_t re_decode_before(const char *text, int64_t at, int *length) {
  int64_t first = at - 1;
  while (((unsigned char)text[first] & 0xC0) == 0x80)
    first--;
  return iris_re_decode(text + first, length);
}

/* As `iris_re_next`; -1 when the table gives up. A match that begins at `limit` or
 * later need not be found. */
#if defined(__GNUC__)
__attribute__((always_inline))
#endif
static inline int re_table_next_before(IrisReSearch *s, int64_t from,
                                       int64_t limit, int64_t *start,
                                       int64_t *end) {
  IrisReTable *t = s->table;
  const unsigned char *text = (const unsigned char *)s->text;
  if (t->ends.len == 0 && !re_table_start(s))
    return -1;
  IrisReCell *const first_row = t->ends.rows[0];
  const uint8_t *class_of = t->class_of;
  int64_t at = t->skips ? re_skip(s, from, limit) : from;
  int64_t last = t->forward[0].ends ? from : -1;
  if (at >= limit && last < 0)
    return 0;
  /* In the first state every way has just begun: a match starts here or later. */
  int64_t fresh = at;
  IrisReCell *row = first_row;
  for (;;) {
    IrisReCell to;
    while (at < limit && !((to = row[class_of[text[at]]]) & RE_LOOK)) {
      row = (IrisReCell *)to;
      at++;
      if (row == first_row)
        fresh = at;
    }
    while (at >= limit) { /* only for what has begun before */
      if (row == first_row && last < 0)
        return 0;
      if ((to = row[class_of[text[at]]]) & RE_LOOK)
        break;
      row = (IrisReCell *)to;
      at++;
      if (row == first_row)
        fresh = at;
    }
    int length = 1, k = class_of[text[at]];
    if (k == t->classes) {
      uint32_t c = iris_re_decode(s->text + at, &length);
      if (!length)
        break;
      k = re_class(t, c);
      to = row[k];
    }
    if (to == RE_LOOK && !(to = re_forward_make(s, row, k)))
      return -1;
    at += length;
    row = RE_ROW(to);
    if (row == first_row)
      fresh = at;
    if (to & RE_LOOK) {
      const IrisReForward *here = &t->forward[row[t->classes + 1]];
      if (here->ends)
        last = at;
      if (here->len <= here->ends) /* nothing better can follow */
        break;
    }
  }
  if (last < 0)
    return 0;

  /* Back to where it starts. */
  const IrisReSet *begin = &t->after[IRIS_RE_TABLE_STEPS];
  int64_t first = last;
  at = last;
  row = t->begins.rows[0];
  if (fresh > last)
    fresh = last;
  while (at > fresh) {
    int length = 1, k = class_of[text[at - 1]];
    if (k == t->classes)
      k = re_class(t, re_decode_before(s->text, at, &length));
    IrisReCell to = row[k];
    if (to == RE_LOOK && !(to = re_backward_make(t, row, k)))
      return -1;
    at -= length;
    row = RE_ROW(to);
    if (to & RE_LOOK) {
      const IrisReSet *here = &t->backward[row[t->classes + 1]];
      if (set_empty(here))
        break;
      if (sets_meet(here, begin))
        first = at;
    }
  }
  *start = first;
  *end = last;
  return 1;
}

static int re_table_next(IrisReSearch *s, int64_t from, int64_t *start,
                         int64_t *end) {
  return re_table_next_before(s, from, INT64_MAX, start, end);
}

/* The first match that begins at `from` or later. */
static int iris_re_next(IrisReSearch *s, int64_t from, int64_t *start,
                        int64_t *end) {
  if (s->table) {
    int there = re_table_next(s, from, start, end);
    if (there >= 0)
      return there;
    re_table_free(s->table);
    s->table = NULL;
  }
  int found = 0;
  int64_t at = from;
  s->way_len = 0;
  s->round++;
  for (;;) {
    if (!found)
      iris_re_follow(s, s->ways, &s->way_len, 0, at, at);
    if (s->way_len == 0 && found)
      return 1;
    int length;
    uint32_t c = iris_re_decode(s->text + at, &length);
    s->round++;
    s->next_len = 0;
    for (int64_t i = 0; i < s->way_len; i++) {
      IrisReWay way = s->ways[i];
      const IrisReStep *step = &s->re.steps[way.step];
      if (step->op == IRIS_RE_FOUND) {
        found = 1;
        *start = way.start;
        *end = at;
        break;
      }
      if (length && iris_re_accepts(s, step, c))
        iris_re_follow(s, s->next, &s->next_len, way.step + 1, way.start,
                       at + length);
    }
    IrisReWay *ways = s->ways;
    s->ways = s->next;
    s->next = ways;
    s->way_len = s->next_len;
    if (!length)
      return found;
    at += length;
  }
}

/* The next match that is not empty, from `*at` on, which it moves past it. At
 * an empty match the search goes on at the next character. */
static int iris_re_step(IrisReSearch *s, int64_t *at, int64_t *start,
                        int64_t *end) {
  while (iris_re_next(s, *at, start, end)) {
    if (*end > *start) {
      *at = *end;
      return 1;
    }
    int length;
    iris_re_decode(s->text + *start, &length);
    if (!length)
      break;
    *at = *start + length;
  }
  return 0;
}

/* ---- Long texts, by several threads -------------------------------------
 *
 * Each thread takes a part of the text and finds the matches that begin in it.
 * They are the matches of one search from the start of the text wherever that
 * search comes to a place between two of them: the next match depends only on
 * where the search goes on. So a match that reaches into a part puts away those
 * that it covers, and from its end on the search is done again until it is at
 * such a place, which is soon. */
#if !defined(__wasm__)
#ifndef RE_PART /* a test makes it small */
#define RE_PART ((int64_t)256 << 10) /* bytes that are worth a part */
#endif

typedef struct {
  const char *pattern;
  const IrisReSearch *whole;
  int64_t lo, hi;
  int64_t *found; /* start and end of each match */
  int64_t n, room;
  int64_t length; /* of all matches together */
  int failed;
} RePart;

/* Matches that follow each other in the text: some of a part, or of `more`. */
typedef struct {
  int64_t *found;
  int64_t at, n; /* `found` from this one on; with -1 for `part`: in `more` */
  int64_t part;
  int64_t length;
  int64_t text_from, out_from, out_end; /* for replacing */
} ReRun;

typedef struct {
  RePart *parts;
  int64_t n_parts;
  int64_t *more;
  int64_t more_n, more_room;
  ReRun *runs;
  int64_t n_runs, runs_room;
  int64_t count, length;
} ReFound;

static void re_found_push(int64_t **found, int64_t *n, int64_t *room,
                          int64_t start, int64_t end) {
  if (*n == *room) {
    *room = *room ? *room * 2 : 256;
    *found = iris_re_alloc(*found, (size_t)*room * 2, sizeof **found);
  }
  (*found)[2 * *n] = start;
  (*found)[2 * *n + 1] = end;
  ++*n;
}

static void *re_part_search(void *arg) {
  RePart *p = (RePart *)arg;
  IrisReSearch s;
  iris_re_open_part(&s, p->pattern, p->whole->text, p->whole->text_len);
  int64_t at = p->lo, start = 0, end = 0;
  int there = -1;
  if (s.table && p->whole->unchecked &&
      !bytes_are_text((const unsigned char *)s.text + p->lo,
                      (size_t)(p->hi - p->lo))) {
    re_table_free(s.table);
    s.table = NULL;
  }
  while (s.table &&
         (there = re_table_next_before(&s, at, p->hi, &start, &end)) == 1 &&
         start < p->hi) {
    if (end == start) { /* one without a length has rules of its own */
      there = -1;
      break;
    }
    re_found_push(&p->found, &p->n, &p->room, start, end);
    p->length += end - start;
    at = end;
  }
  p->failed = there < 0;
  iris_re_close(&s);
  return NULL;
}

static void re_run_add(ReFound *f, int64_t part, int64_t at, int64_t n,
                       int64_t length) {
  if (!n)
    return;
  if (f->n_runs == f->runs_room) {
    f->runs_room = f->runs_room ? f->runs_room * 2 : 64;
    f->runs = iris_re_alloc(f->runs, (size_t)f->runs_room, sizeof *f->runs);
  }
  ReRun *r = &f->runs[f->n_runs++];
  memset(r, 0, sizeof *r);
  r->part = part;
  r->at = at;
  r->n = n;
  r->length = length;
  f->count += n;
  f->length += length;
}

static void re_found_free(ReFound *f) {
  for (int64_t i = 0; i < f->n_parts; i++)
    free(f->parts[i].found);
  free(f->parts);
  free(f->more);
  free(f->runs);
}

/* All matches of `s` in its text, found by several threads. 0 when the text is
 * short or the pattern does not allow it: then nothing is done, but the text is
 * checked. */
static int re_find_parts_unchecked(IrisReSearch *s, const char *pattern,
                                   ReFound *f) {
  memset(f, 0, sizeof *f);
  int64_t parts = s->text_len / RE_PART, most = iris_hw_threads() * PAR_CUT;
  if (parts > most)
    parts = most;
  if (parts < 4 || most < 8 || !s->table)
    return 0;
  if ((s->table->ends.len == 0 && !re_table_start(s)) || s->table->forward[0].ends)
    return 0;
  f->parts = iris_re_alloc(NULL, (size_t)parts, sizeof *f->parts);
  f->n_parts = parts;
  memset(f->parts, 0, (size_t)parts * sizeof *f->parts);
  int64_t lo = 0;
  for (int64_t i = 0; i < parts; i++) {
    int64_t hi = i + 1 == parts ? s->text_len : s->text_len / parts * (i + 1);
    while (hi < s->text_len && ((unsigned char)s->text[hi] & 0xC0) == 0x80)
      hi++; /* not inside a character */
    f->parts[i].pattern = pattern;
    f->parts[i].whole = s;
    f->parts[i].lo = lo;
    f->parts[i].hi = hi;
    lo = hi;
  }
  par_run(re_part_search, f->parts, sizeof *f->parts, parts);
  int64_t at = 0; /* where the one search would go on */
  for (int64_t i = 0; i < parts; i++) {
    RePart *p = &f->parts[i];
    int64_t j = 0, more_from = f->more_n, more_length = 0;
    int together = 0;
    while (!p->failed && at < p->hi) {
      while (j < p->n && p->found[2 * j] < at)
        j++;
      if (j == 0 || p->found[2 * j - 1] <= at) {
        together = 1;
        break;
      }
      int64_t start, end;
      int there = re_table_next_before(s, at, p->hi, &start, &end);
      if (there < 0 || (there && end == start))
        p->failed = 1;
      if (there != 1 || p->failed || start >= p->hi)
        break;
      re_found_push(&f->more, &f->more_n, &f->more_room, start, end);
      more_length += end - start;
      at = end;
    }
    if (p->failed) {
      re_found_free(f);
      return 0;
    }
    re_run_add(f, -1, more_from, f->more_n - more_from, more_length);
    if (together && j < p->n) {
      int64_t length = p->length;
      for (int64_t k = 0; k < j; k++)
        length -= p->found[2 * k + 1] - p->found[2 * k];
      re_run_add(f, i, j, p->n - j, length);
      at = p->found[2 * p->n - 1];
    }
  }
  for (int64_t i = 0; i < f->n_runs; i++) {
    ReRun *r = &f->runs[i];
    r->found = (r->part < 0 ? f->more : f->parts[r->part].found) + 2 * r->at;
  }
  return 1;
}

static int re_find_parts(IrisReSearch *s, const char *pattern, ReFound *f) {
  int yes = re_find_parts_unchecked(s, pattern, f);
  if (yes)
    s->unchecked = 0;
  else if (s->unchecked)
    re_check_text(s);
  return yes;
}

typedef struct {
  const IrisReSearch *whole;
  const ReRun *run;
  const char *replacement;
  size_t rlen;
  char *out;
} ReCopy;

static void *re_run_copy(void *arg) {
  const ReCopy *c = (const ReCopy *)arg;
  const ReRun *r = c->run;
  const char *text = c->whole->text;
  int64_t kept = r->text_from, len = r->out_from;
  const int64_t safe_text = c->whole->text_len - 16, safe_out = r->out_end - 16;
  for (int64_t i = 0; i < r->n; i++) {
    int64_t before = r->found[2 * i] - kept;
    if (before <= 16 && kept <= safe_text && len <= safe_out)
      memcpy(c->out + len, text + kept, 16); /* one step for a short piece */
    else
      memcpy(c->out + len, text + kept, (size_t)before);
    len += before;
    if (c->rlen == 1)
      c->out[len] = c->replacement[0];
    else
      memcpy(c->out + len, c->replacement, c->rlen);
    len += (int64_t)c->rlen;
    kept = r->found[2 * i + 1];
  }
  return NULL;
}

/* The text with every match replaced, or NULL as `re_find_parts`. */
static char *re_replace_parts(IrisReSearch *s, const char *pattern,
                              const char *replacement, size_t rlen) {
  ReFound f;
  if (!re_find_parts(s, pattern, &f))
    return NULL;
  size_t size = (size_t)(s->text_len - f.length) + (size_t)f.count * rlen;
  char *out = (char *)xmalloc(size + 1);
  ReCopy *copies = iris_re_alloc(NULL, (size_t)f.n_runs + 1, sizeof *copies);
  int64_t kept = 0, len = 0;
  for (int64_t i = 0; i < f.n_runs; i++) {
    ReRun *r = &f.runs[i];
    r->text_from = kept;
    r->out_from = len;
    kept = r->found[2 * r->n - 1];
    len += kept - r->text_from - r->length + r->n * (int64_t)rlen;
    r->out_end = len;
    copies[i].whole = s;
    copies[i].run = r;
    copies[i].replacement = replacement;
    copies[i].rlen = rlen;
    copies[i].out = out;
  }
  if (f.n_runs > 1)
    par_run(re_run_copy, copies, sizeof *copies, f.n_runs);
  else if (f.n_runs)
    re_run_copy(copies);
  memcpy(out + len, s->text + kept, (size_t)(s->text_len - kept));
  out[size] = '\0';
  free(copies);
  re_found_free(&f);
  return out;
}
#endif

int iris_regex_match(const char *pattern, const char *str) {
  IrisReSearch s;
  int64_t start, end;
  iris_re_open(&s, pattern ? pattern : "", str ? str : "");
  int found = iris_re_next(&s, 0, &start, &end);
  iris_re_close(&s);
  return found;
}

static void re_push_match(IrisList *results, const IrisReSearch *s,
                          int64_t start, int64_t end) {
  size_t len = (size_t)(end - start);
  char *match = (char *)xmalloc(len + 1);
  memcpy(match, s->text + start, len);
  match[len] = '\0';
  iris_list_push(results, iris_box_str(match));
  xfree(match);
}

IrisList *iris_regex_find_all(const char *pattern, const char *str) {
  IrisList *results = iris_list_new();
  IrisReSearch s;
  int64_t at = 0, start, end;
  iris_re_open_part(&s, pattern ? pattern : "", str ? str : "",
                    (int64_t)strlen(str ? str : ""));
#if !defined(__wasm__)
  ReFound f;
  if (re_find_parts(&s, pattern ? pattern : "", &f)) {
    for (int64_t i = 0; i < f.n_runs; i++)
      for (int64_t k = 0; k < f.runs[i].n; k++)
        re_push_match(results, &s, f.runs[i].found[2 * k],
                      f.runs[i].found[2 * k + 1]);
    re_found_free(&f);
    iris_re_close(&s);
    return results;
  }
#endif
  if (s.unchecked)
    re_check_text(&s);
  while (iris_re_step(&s, &at, &start, &end))
    re_push_match(results, &s, start, end);
  iris_re_close(&s);
  return results;
}

/* `str` with its first match replaced, or with all of them. */
static char *iris_re_replace(const char *pattern, const char *str,
                             const char *replacement, int all) {
  IrisReSearch s;
  int64_t at = 0, start, end, kept = 0;
  if (!replacement)
    replacement = "";
  iris_re_open_part(&s, pattern ? pattern : "", str ? str : "",
                    (int64_t)strlen(str ? str : ""));
  size_t rlen = strlen(replacement);
#if !defined(__wasm__)
  char *whole =
      all ? re_replace_parts(&s, pattern ? pattern : "", replacement, rlen) : NULL;
  if (whole) {
    iris_re_close(&s);
    return whole;
  }
#endif
  if (s.unchecked)
    re_check_text(&s);
  /* Memory that is never written costs nothing: some room to grow. */
  size_t cap = (size_t)s.text_len + (size_t)s.text_len / 4 + rlen + 32, len = 0;
  char *out = (char *)xmalloc(cap);
  while (iris_re_step(&s, &at, &start, &end)) {
    size_t before = (size_t)(start - kept);
    size_t need = len + before + rlen + (size_t)(s.text_len - end) + 1;
    if (need > cap) {
      cap = need * 2;
      out = (char *)xrealloc(out, cap);
    }
    if (before <= 16 && kept + 16 <= s.text_len && len + 16 <= cap)
      memcpy(out + len, s.text + kept, 16); /* one step for a short piece */
    else
      memcpy(out + len, s.text + kept, before);
    if (rlen == 1)
      out[len + before] = replacement[0];
    else
      memcpy(out + len + before, replacement, rlen);
    len += before + rlen;
    kept = end;
    if (!all)
      break;
  }
  size_t rest = (size_t)(s.text_len - kept);
  memcpy(out + len, s.text + kept, rest);
  out[len + rest] = '\0';
  iris_re_close(&s);
  return out;
}

char *iris_regex_replace(const char *pattern, const char *str,
                         const char *replacement) {
  return iris_re_replace(pattern, str, replacement, 0);
}

char *iris_regex_replace_all(const char *pattern, const char *str,
                             const char *replacement) {
  return iris_re_replace(pattern, str, replacement, 1);
}

/* ======================================================================== */
/*  DateTime                                                                */
/* ======================================================================== */

/* The current time in UTC, as the interpreter gives it: native code used
 * local time, with no `Z`, so the backends disagreed by the time zone
 * (known-issues #161). */
char *iris_datetime_now(void) {
  time_t t = time(NULL);
  struct tm *tm = gmtime(&t);
  char buf[64];
  strftime(buf, sizeof(buf), "%Y-%m-%dT%H:%M:%SZ", tm);
  /* A plain runtime string, released like any other: returning the
   * inside of `iris_box_str(buf)` left the box allocated (one leak per
   * call under IRIS_LEAK_CHECK). */
  size_t len = strlen(buf);
  char *result = (char *)xmalloc(len + 1);
  memcpy(result, buf, len + 1);
  return result;
}

/* Seconds since the epoch, as `f64`: the builtin's declared type. It
 * returned `int64_t`, which native code read as a `double` (0). */
double iris_datetime_timestamp(void) { return (double)time(NULL); }

/* What `%code` stands for in `datetime_format`, in `out`; 0 for a code it does
 * not have. UTC and English names, whatever the computer is set to. */
static int time_piece(char code, time_t t, const struct tm *tm, char *out,
                      size_t cap) {
  static const char *const days[] = {"Sunday",   "Monday", "Tuesday",
                                     "Wednesday", "Thursday", "Friday",
                                     "Saturday"};
  static const char *const months[] = {
      "January", "February", "March",     "April",   "May",      "June",
      "July",    "August",   "September", "October", "November", "December"};
  int year = tm->tm_year + 1900, month = tm->tm_mon + 1, day = tm->tm_mday;
  int hour = tm->tm_hour, minute = tm->tm_min, second = tm->tm_sec;
  int half = hour % 12 ? hour % 12 : 12;
  switch (code) {
  case 'Y': return snprintf(out, cap, "%04d", year);
  case 'y': return snprintf(out, cap, "%02d", year % 100);
  case 'm': return snprintf(out, cap, "%02d", month);
  case 'd': return snprintf(out, cap, "%02d", day);
  case 'e': return snprintf(out, cap, "%2d", day);
  case 'j': return snprintf(out, cap, "%03d", tm->tm_yday + 1);
  case 'H': return snprintf(out, cap, "%02d", hour);
  case 'I': return snprintf(out, cap, "%02d", half);
  case 'M': return snprintf(out, cap, "%02d", minute);
  case 'S': return snprintf(out, cap, "%02d", second);
  case 'p': return snprintf(out, cap, "%s", hour < 12 ? "AM" : "PM");
  case 'a': return snprintf(out, cap, "%.3s", days[tm->tm_wday]);
  case 'A': return snprintf(out, cap, "%s", days[tm->tm_wday]);
  case 'b': return snprintf(out, cap, "%.3s", months[tm->tm_mon]);
  case 'B': return snprintf(out, cap, "%s", months[tm->tm_mon]);
  case 'u': return snprintf(out, cap, "%d", tm->tm_wday ? tm->tm_wday : 7);
  case 'w': return snprintf(out, cap, "%d", tm->tm_wday);
  case 'F': return snprintf(out, cap, "%04d-%02d-%02d", year, month, day);
  case 'T': return snprintf(out, cap, "%02d:%02d:%02d", hour, minute, second);
  case 'R': return snprintf(out, cap, "%02d:%02d", hour, minute);
  case 'D': return snprintf(out, cap, "%02d/%02d/%02d", month, day, year % 100);
  case 's': return snprintf(out, cap, "%lld", (long long)t);
  case 'z': return snprintf(out, cap, "+0000");
  case 'Z': return snprintf(out, cap, "UTC");
  case 'n': return snprintf(out, cap, "\n");
  case 't': return snprintf(out, cap, "\t");
  case '%': return snprintf(out, cap, "%%");
  default: return 0;
  }
}

/* `datetime_format(fmt)`: the current UTC time. A code `time_piece` does not
 * have stays as written. */
char *iris_datetime_format(const char *fmt) {
  time_t t = time(NULL);
  struct tm *tm = gmtime(&t);
  if (!fmt)
    fmt = "";
  size_t cap = strlen(fmt) * 2 + 32, len = 0;
  char *out = (char *)xmalloc(cap);
  for (const char *p = fmt; *p; p++) {
    char piece[32];
    int n = p[0] == '%' && p[1] ? time_piece(p[1], t, tm, piece, sizeof piece) : 0;
    if (n > 0) {
      p++;
    } else {
      piece[0] = *p;
      n = 1;
    }
    if (len + (size_t)n + 1 > cap) {
      cap = (len + (size_t)n + 1) * 2;
      out = (char *)xrealloc(out, cap);
    }
    memcpy(out + len, piece, (size_t)n);
    len += (size_t)n;
  }
  out[len] = '\0';
  return out;
}

/* ======================================================================== */
/*  OS / Path                                                               */
/* ======================================================================== */

char *iris_cwd(void) {
  char buf[4096];
#ifdef _WIN32
  if (_getcwd(buf, sizeof(buf)))
#else
  if (getcwd(buf, sizeof(buf)))
#endif
  {
    size_t len = strlen(buf);
    char *result = (char *)xmalloc(len + 1);
    memcpy(result, buf, len + 1);
    return result;
  }
  char *e = (char *)xmalloc(1);
  e[0] = '\0';
  return e;
}

IrisList *iris_listdir(const char *path) {
  iris_sandbox_require_fs_read(path);
  IrisList *list = iris_list_new();
  if (!path || !*path)
    return list;
#ifdef _WIN32
  char name[4096];
  WIN32_FIND_DATAW fd;
  snprintf(name, sizeof(name), "%s\\*", path);
  HANDLE h = win_find(name, &fd);
  if (h == INVALID_HANDLE_VALUE)
    return list;
  do {
    win_fit(fd.cFileName, name, sizeof(name));
    if (strcmp(name, ".") != 0 && strcmp(name, "..") != 0)
      iris_list_push(list, iris_box_str(name));
  } while (FindNextFileW(h, &fd));
  FindClose(h);
#else
  DIR *d = opendir(path);
  if (!d)
    return list;
  struct dirent *ent;
  while ((ent = readdir(d)) != NULL) {
    if (strcmp(ent->d_name, ".") != 0 && strcmp(ent->d_name, "..") != 0)
      iris_list_push(list, iris_box_str(ent->d_name));
  }
  closedir(d);
#endif
  return list;
}

char *iris_path_join(const char *a, const char *b) {
  if (!a || !b) {
    char *e = (char *)xmalloc(1);
    e[0] = '\0';
    return e;
  }
  size_t alen = strlen(a), blen = strlen(b);
  /* A path that starts at a root, or a drive, stands alone. */
#ifdef _WIN32
  char sep = '\\';
  int drive = alen > 1 && a[1] == ':' && isalpha((unsigned char)*a);
  if (blen > 1 && b[1] == ':' && isalpha((unsigned char)*b))
    alen = 0;
  else if (*b == '/' || *b == '\\')
    alen = drive ? 2 : 0;
  int glue = alen == 2 && drive;
#else
  char sep = '/';
  if (*b == '/')
    alen = 0;
  int glue = 0;
#endif
  char *result = (char *)xmalloc(alen + blen + 2);
  memcpy(result, a, alen);
  if (alen > 0 && !glue && a[alen - 1] != '/' && a[alen - 1] != sep) {
    result[alen] = sep;
    memcpy(result + alen + 1, b, blen);
    result[alen + 1 + blen] = '\0';
  } else {
    memcpy(result + alen, b, blen);
    result[alen + blen] = '\0';
  }
  return result;
}

int iris_path_exists(const char *path) {
  iris_sandbox_require_fs_read(path);
  if (!path)
    return 0;
#ifdef _WIN32
  return _access(path, 0) == 0;
#else
  return access(path, F_OK) == 0;
#endif
}

/* Both return 1 on success and 0 on failure: generated code declares them
 * returning a bool and reads the low bit, so the 0 / -1 they used to return
 * read back inverted -- `mkdir` was false when it succeeded. */

static int iris_is_dir(const char *path) {
#ifdef _WIN32
  DWORD attrs = GetFileAttributesA(path);
  return attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY);
#elif defined(__wasm__)
  struct stat st;
  return stat(path, &st) == 0 && S_ISDIR(st.st_mode);
#else
  struct stat st;
  return stat(path, &st) == 0 && S_ISDIR(st.st_mode);
#endif
}

/* Create `path` and any missing parents, as the interpreter does; a
 * directory that already exists is success. */
int iris_mkdir(const char *path) {
  iris_sandbox_require_fs_write(path);
  if (!path || !*path)
    return 0;
  size_t n = strlen(path);
  char *buf = (char *)malloc(n + 1);
  if (!buf)
    return 0;
  memcpy(buf, path, n + 1);
  for (size_t i = 1; i <= n; i++) {
#ifdef _WIN32
    int cut = buf[i] == '/' || buf[i] == '\\';
#else
    int cut = buf[i] == '/';
#endif
    if (i == n || cut) {
      char saved = buf[i];
      buf[i] = 0;
      /* Skip a drive prefix such as "C:". */
      if (!(i == 2 && buf[1] == ':') && !iris_is_dir(buf)) {
#ifdef _WIN32
        _mkdir(buf);
#else
        mkdir(buf, 0755);
#endif
      }
      buf[i] = saved;
    }
  }
  free(buf);
  return iris_is_dir(path) ? 1 : 0;
}

int iris_remove_file(const char *path) {
  iris_sandbox_require_fs_write(path);
  if (!path)
    return 0;
#ifdef _WIN32
  return remove(path) == 0 ? 1 : 0;
#else
  return unlink(path) == 0 ? 1 : 0; /* `remove` also takes empty folders */
#endif
}

/* ======================================================================== */
/*  Type introspection                                                      */
/* ======================================================================== */

char *iris_type_of(IrisVal *val) {
  if (!val)
    return iris_box_str("unit")->str;
  const char *name;
  switch (val->tag) {
  case IRIS_TAG_I64:
    name = "i64";
    break;
  case IRIS_TAG_I32:
    name = "i32";
    break;
  case IRIS_TAG_F64:
    name = "f64";
    break;
  case IRIS_TAG_F32:
    name = "f32";
    break;
  case IRIS_TAG_BOOL:
    name = "bool";
    break;
  case IRIS_TAG_STR:
    name = "str";
    break;
  case IRIS_TAG_LIST:
    name = "list";
    break;
  case IRIS_TAG_MAP:
    name = "map";
    break;
  case IRIS_TAG_OPTION:
    name = "option";
    break;
  case IRIS_TAG_RESULT:
    name = "result";
    break;
  case IRIS_TAG_CLOSURE:
    name = "closure";
    break;
  case IRIS_TAG_TUPLE:
    name = "tuple";
    break;
  case IRIS_TAG_STRUCT:
    name = "struct";
    break;
  case IRIS_TAG_CHAN:
    name = "channel";
    break;
  case IRIS_TAG_ATOMIC:
    name = "atomic";
    break;
  case IRIS_TAG_MUTEX:
    name = "mutex";
    break;
  case IRIS_TAG_GRAD:
    name = "grad";
    break;
  case IRIS_TAG_SPARSE:
    name = "sparse";
    break;
  case IRIS_TAG_UNIT:
    name = "unit";
    break;
  case IRIS_TAG_ENUM:
    name = "enum";
    break;
  case IRIS_TAG_NATIVE_OBJECT:
    name = "native_object";
    break;
  case IRIS_TAG_TASK:
    name = "task";
    break;
  default:
    name = "unknown";
    break;
  }
  size_t len = strlen(name);
  char *result = (char *)xmalloc(len + 1);
  memcpy(result, name, len + 1);
  return result;
}

/* ======================================================================== */
/*  Random                                                                  */
/* ======================================================================== */

/*
 * Deterministic, seedable RNG -- SplitMix64.
 *
 * This replaces libc `rand()`/`srand()`, which was wrong here in three
 * separate ways:
 *
 *   1. It could not be seeded from IRIS, so an evolved system could never be
 *      replayed. For a language whose pitch is a *verifiable* autonomy layer,
 *      a self-evolving system that cannot be reproduced cannot be audited --
 *      you cannot ask "how did it get here" and get an answer.
 *   2. `RAND_MAX` is 32767 on this toolchain, so `rand()/RAND_MAX` produced
 *      only 32768 distinct values. Evolutionary search over a genome of f64
 *      genes was quantising every draw to 15 bits.
 *   3. The interpreter used an entirely different generator (a chained
 *      `DefaultHasher`), so the two backends produced different sequences for
 *      the same program -- and kept two independent streams besides, one for
 *      `random` and one for `random_range`.
 *
 * SplitMix64 is used because it is exactly reproducible with plain 64-bit
 * wrapping arithmetic, which means the Rust interpreter can implement it bit
 * for bit. `src/interp/mod.rs` carries the identical constants; the two are
 * asserted equal in tests/test_random_determinism.iris. Changing one without
 * the other reintroduces the divergence this replaced.
 */

static uint64_t iris_rng_state = 0;
static int64_t iris_rng_seed_value = 0;
static int iris_rng_seeded = 0;

static void iris_rng_autoseed(void) {
  if (iris_rng_seeded)
    return;
  uint64_t seed = (uint64_t)time(NULL);
#ifdef _WIN32
  seed ^= ((uint64_t)GetCurrentProcessId() << 16);
  seed ^= ((uint64_t)GetTickCount() & 0xFFFFu);
#else
  seed ^= ((uint64_t)getpid() << 16);
  {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    seed ^= ((uint64_t)ts.tv_nsec & 0xFFFFu);
  }
#endif
  iris_rng_state = seed;
  iris_rng_seed_value = (int64_t)seed;
  iris_rng_seeded = 1;
}

static uint64_t iris_rng_next(void) {
  iris_rng_autoseed();
  iris_rng_state += 0x9E3779B97F4A7C15ULL;
  uint64_t z = iris_rng_state;
  z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9ULL;
  z = (z ^ (z >> 27)) * 0x94D049BB133111EBULL;
  return z ^ (z >> 31);
}

/* Set the stream. Returns the seed, so a run can log what it used. */
int64_t iris_seed(int64_t seed) {
  iris_rng_state = (uint64_t)seed;
  iris_rng_seed_value = seed;
  iris_rng_seeded = 1;
  return seed;
}

/* The seed currently in effect, auto-generating one if never set. This is what
 * makes a run reproducible after the fact: print it, pass it back to seed(). */
int64_t iris_random_seed(void) {
  iris_rng_autoseed();
  return iris_rng_seed_value;
}

double iris_random(void) {
  /* Top 53 bits scaled into [0, 1) -- the full mantissa, no quantisation. */
  return (double)(iris_rng_next() >> 11) / 9007199254740992.0;
}

int64_t iris_random_range(int64_t lo, int64_t hi) {
  if (hi <= lo)
    return lo;
  uint64_t span = (uint64_t)(hi - lo);
  return lo + (int64_t)(iris_rng_next() % span);
}

/* ======================================================================== */
/*  Hashing / Encoding                                                      */
/* ======================================================================== */

int64_t iris_hash(const char *str) {
  if (!str)
    return 0;
  /* djb2 hash */
  uint64_t hash = 5381;
  int c;
  while ((c = (unsigned char)*str++))
    hash = ((hash << 5) + hash) + c;
  return (int64_t)hash;
}

static const char b64_table[] =
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

char *iris_base64_encode(const char *str) {
  if (!str) {
    char *e = (char *)xmalloc(1);
    e[0] = '\0';
    return e;
  }
  size_t slen = strlen(str);
  size_t olen = 4 * ((slen + 2) / 3);
  char *out = (char *)xmalloc(olen + 1);
  size_t j = 0;
  for (size_t i = 0; i < slen; i += 3) {
    uint32_t a = (unsigned char)str[i];
    uint32_t b = (i + 1 < slen) ? (unsigned char)str[i + 1] : 0;
    uint32_t c = (i + 2 < slen) ? (unsigned char)str[i + 2] : 0;
    uint32_t triple = (a << 16) | (b << 8) | c;
    out[j++] = b64_table[(triple >> 18) & 0x3F];
    out[j++] = b64_table[(triple >> 12) & 0x3F];
    out[j++] = (i + 1 < slen) ? b64_table[(triple >> 6) & 0x3F] : '=';
    out[j++] = (i + 2 < slen) ? b64_table[triple & 0x3F] : '=';
  }
  out[j] = '\0';
  return out;
}

static int b64_decode_char(char c) {
  if (c >= 'A' && c <= 'Z')
    return c - 'A';
  if (c >= 'a' && c <= 'z')
    return c - 'a' + 26;
  if (c >= '0' && c <= '9')
    return c - '0' + 52;
  if (c == '+')
    return 62;
  if (c == '/')
    return 63;
  return -1;
}

/* The bytes that base64 text stands for. Blanks and line ends between the
 * characters are skipped and the closing '=' may be left out; "" when the text
 * is not base64. */
char *iris_base64_decode(const char *str) {
  size_t slen = str ? strlen(str) : 0;
  char *out = (char *)xmalloc(slen / 4 * 3 + 4);
  size_t j = 0, digits = 0, pads = 0;
  uint32_t bits = 0;
  for (size_t i = 0; i < slen; i++) {
    char c = str[i];
    if (c == ' ' || c == '\t' || c == '\n' || c == '\r')
      continue;
    int digit = b64_decode_char(c);
    if (c == '=')
      pads++;
    if (c != '=' && (digit < 0 || pads > 0)) {
      out[0] = '\0';
      return out;
    }
    if (c == '=')
      continue;
    bits = (bits << 6) | (uint32_t)digit;
    if (++digits % 4 != 1) /* the first of four holds no whole byte yet */
      out[j++] = (char)((bits >> (6 - 2 * ((digits - 1) % 4))) & 0xFF);
  }
  if (digits % 4 == 1 || pads > 2 || (pads > 0 && (digits + pads) % 4 != 0))
    j = 0;
  out[j] = '\0';
  return out;
}

/* ======================================================================== */
/*  String extras                                                           */
/* ======================================================================== */

/* The idx-th character (UTF-8 sequence) of `str`, as the interpreter counts
 * them; "" when there is none. This returned the idx-th byte, which split a
 * multibyte character and disagreed with the interpreter. */
char *iris_char_at(const char *str, int64_t idx) {
  const unsigned char *p = (const unsigned char *)str;
  int64_t n = 0;
  while (p && *p && idx >= 0) {
    size_t w = 1;
    while (p[w] && (p[w] & 0xC0) == 0x80)
      w++;
    if (n == idx) {
      char *result = (char *)xmalloc(w + 1);
      memcpy(result, p, w);
      result[w] = '\0';
      return result;
    }
    p += w;
    n++;
  }
  char *e = (char *)xmalloc(1);
  e[0] = '\0';
  return e;
}

char *iris_str_reverse(const char *str) {
  if (!str) {
    char *e = (char *)xmalloc(1);
    e[0] = '\0';
    return e;
  }
  size_t len = strlen(str);
  char *result = (char *)xmalloc(len + 1);
  for (size_t i = 0; i < len;) {
    size_t n = utf8_char_len(str + i);
    memcpy(result + len - i - n, str + i, n);
    i += n;
  }
  result[len] = '\0';
  return result;
}

/* ======================================================================== */
/*  Phase 105: Extended builtins                                            */
/* ======================================================================== */

/* -- String extras -- */

/* Characters of a UTF-8 string, as the interpreter counts them: every byte
 * but the ones that continue a character. */
static size_t utf8_chars(const char *s) {
  size_t n = 0;
  for (; *s; s++)
    n += ((unsigned char)*s & 0xC0) != 0x80;
  return n;
}

char *iris_fmt_fixed(double x, int64_t decimals) {
  if (decimals < 0)
    decimals = 0;
  if (decimals > 300)
    decimals = 300;
  if (x != x)
    return xstrdup("nan");
  int n = snprintf(NULL, 0, "%.*f", (int)decimals, x);
  char *r = (char *)xmalloc((size_t)n + 1);
  snprintf(r, (size_t)n + 1, "%.*f", (int)decimals, x);
  return r;
}

char *iris_fmt_pad(const char *str, int64_t width, int64_t side) {
  if (!str)
    str = "";
  size_t bytes = strlen(str), chars = utf8_chars(str);
  size_t fill = width > (int64_t)chars ? (size_t)width - chars : 0;
  size_t before = side == 0 ? 0 : side == 1 ? fill / 2 : fill;
  size_t sign = side == 3 && str[0] == '-' ? 1 : 0;
  char *r = (char *)xmalloc(bytes + fill + 1);
  memcpy(r, str, sign);
  memset(r + sign, side == 3 ? '0' : ' ', before);
  memcpy(r + sign + before, str + sign, bytes - sign);
  memset(r + before + bytes, ' ', fill - before);
  r[bytes + fill] = '\0';
  return r;
}

/* `str` filled to `width` characters with the first character of `pad`. The
 * width counted bytes, so text outside ASCII was padded short natively. */
static char *pad_text(const char *str, int64_t width, const char *pad,
                      int left) {
  if (!str)
    str = "";
  if (!pad || pad[0] == '\0')
    pad = " ";
  size_t unit = 1;
  while (((unsigned char)pad[unit] & 0xC0) == 0x80)
    unit++;
  size_t bytes = strlen(str), chars = utf8_chars(str);
  size_t fill = width > (int64_t)chars ? (size_t)width - chars : 0;
  char *r = (char *)xmalloc(bytes + fill * unit + 1);
  char *at = r;
  if (!left) {
    memcpy(at, str, bytes);
    at += bytes;
  }
  for (size_t i = 0; i < fill; i++, at += unit)
    memcpy(at, pad, unit);
  if (left) {
    memcpy(at, str, bytes);
    at += bytes;
  }
  *at = '\0';
  return r;
}

char *iris_str_pad_left(const char *str, int64_t width, const char *pad) {
  return pad_text(str, width, pad, 1);
}

char *iris_str_pad_right(const char *str, int64_t width, const char *pad) {
  return pad_text(str, width, pad, 0);
}

IrisList *iris_str_chars(const char *str) {
  if (!str)
    return iris_list_new();
  IrisList *l = iris_list_new();
  size_t len = strlen(str);
  size_t i = 0;
  while (i < len) {
    unsigned char b = (unsigned char)str[i];
    size_t step = 1;
    if ((b & 0xE0) == 0xC0 && i + 1 < len &&
        (((unsigned char)str[i + 1] & 0xC0) == 0x80)) {
      step = 2;
    } else if ((b & 0xF0) == 0xE0 && i + 2 < len &&
               (((unsigned char)str[i + 1] & 0xC0) == 0x80) &&
               (((unsigned char)str[i + 2] & 0xC0) == 0x80)) {
      step = 3;
    } else if ((b & 0xF8) == 0xF0 && i + 3 < len &&
               (((unsigned char)str[i + 1] & 0xC0) == 0x80) &&
               (((unsigned char)str[i + 2] & 0xC0) == 0x80) &&
               (((unsigned char)str[i + 3] & 0xC0) == 0x80)) {
      step = 4;
    }
    char *c = (char *)xmalloc(step + 1);
    memcpy(c, str + i, step);
    c[step] = '\0';
    iris_list_push(l, box_owned_str(c));
    i += step;
  }
  return l;
}

IrisList *iris_str_bytes(const char *str) {
  if (!str)
    return iris_list_new();
  IrisList *l = iris_list_new();
  size_t len = strlen(str);
  for (size_t i = 0; i < len; i++) {
    iris_list_push_i64(l, (int64_t)(unsigned char)str[i]);
  }
  return l;
}

int64_t iris_str_count(const char *str, const char *sub) {
  if (!str || !sub || sub[0] == '\0')
    return 0;
  int64_t count = 0;
  size_t sublen = strlen(sub);
  const char *p = str;
  while ((p = strstr(p, sub)) != NULL) {
    count++;
    p += sublen;
  }
  return count;
}

/* -- Math constants / predicates -- */

double iris_math_pi(void) { return 3.14159265358979323846; }
double iris_math_e(void) { return 2.71828182845904523536; }
double iris_math_inf(void) {
  volatile double zero = 0.0;
  return 1.0 / zero; /* +Infinity */
}
int iris_is_nan(double x) { return x != x; }
int iris_is_inf(double x) {
  volatile double zero = 0.0;
  return (x == (1.0 / zero)) || (x == -(1.0 / zero));
}

/* -- OS / System -- */

char *iris_env_get(const char *key) {
  if (!key) {
    char *e = (char *)xmalloc(1);
    e[0] = '\0';
    return e;
  }
  const char *val = getenv(key);
  if (!val) {
    char *e = (char *)xmalloc(1);
    e[0] = '\0';
    return e;
  }
  size_t len = strlen(val);
  char *r = (char *)xmalloc(len + 1);
  memcpy(r, val, len + 1);
  return r;
}

/* Sets a variable of the environment; 0 when it cannot be. */
static int iris_env_put(const char *key, const char *val) {
  if (!key || !*key || strchr(key, '='))
    return 0;
#ifdef _WIN32
  return _putenv_s(key, val ? val : "") == 0;
#else
  return setenv(key, val ? val : "", 1) == 0;
#endif
}

#if !defined(__wasm__)
static void iris_env_drop(const char *key) {
#ifdef _WIN32
  wchar_t *wide = win_wide(key);
  if (wide) {
    _wputenv_s(wide, L"");
    SetEnvironmentVariableW(wide, NULL);
  }
  free(wide);
#else
  unsetenv(key);
#endif
}
#endif

/* Whether the variable was set: `env_set` is a `bool`, and returning
 * nothing left native code reading a stale register (known-issues #161). */
int iris_env_set(const char *key, const char *val) {
  iris_sandbox_require_process(key ? key : "env_set");
  return iris_env_put(key, val);
}

int64_t iris_exit_code(int64_t code) {
  iris_sandbox_require_process("exit");
  exit((int)code);
}

/* What a command printed, with "\n" line ends, as UTF-8. NULL when it cannot be
 * started. */
static char *command_output(const char *command) {
#if defined(__wasm__)
  (void)command;
  return NULL;
#else
  fflush(stdout); /* what this program printed comes first */
#ifdef _WIN32
  FILE *fp = _popen(command, "r");
#else
  FILE *fp = popen(command, "r");
#endif
  if (!fp)
    return NULL;
  size_t cap = 4096, len = 0, n;
  char *text = (char *)xmalloc(cap + 1);
  while ((n = fread(text + len, 1, cap - len, fp)) > 0) {
    len += n;
    if (len == cap) {
      cap *= 2;
      text = (char *)xrealloc(text, cap + 1);
    }
  }
  text[len] = '\0';
#ifdef _WIN32
  _pclose(fp);
  /* Programs of Windows itself print in the console's own code page. */
  if (!MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, text, -1, NULL, 0)) {
    UINT page = GetConsoleOutputCP();
    if (page == 0 || page == CP_UTF8)
      page = GetOEMCP();
    int size = MultiByteToWideChar(page, 0, text, -1, NULL, 0);
    wchar_t *wide = (wchar_t *)xmalloc(((size_t)size + 1) * sizeof *wide);
    wide[MultiByteToWideChar(page, 0, text, -1, wide, size)] = 0;
    xfree(text);
    size = WideCharToMultiByte(CP_UTF8, 0, wide, -1, NULL, 0, NULL, NULL);
    text = (char *)xcalloc((size_t)size + 1, 1);
    WideCharToMultiByte(CP_UTF8, 0, wide, -1, text, size, NULL, NULL);
    xfree(wide);
  }
#else
  pclose(fp);
#endif
  return text;
#endif
}

char *iris_exec_cmd(const char *cmd) {
  iris_sandbox_require_process(cmd);
  char *text = cmd ? command_output(cmd) : NULL;
  return text ? text : xstrdup("");
}

int64_t iris_pid(void) {
#ifdef _WIN32
  return (int64_t)GetCurrentProcessId();
#else
  return (int64_t)getpid();
#endif
}

/* -- Crypto (iris_uuid is in iris_crypto_ed25519.h) -- */

/* Minimal SHA-256 */
static const uint32_t sha256_K[64] = {
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1,
    0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
    0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
    0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147,
    0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
    0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
    0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
    0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
    0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
};

static uint32_t sha256_rotr(uint32_t x, int n) {
  return (x >> n) | (x << (32 - n));
}

char *iris_sha256(const char *input) {
  if (!input) {
    char *e = (char *)xmalloc(65);
    memset(e, '0', 64);
    e[64] = '\0';
    return e;
  }
  size_t ilen = strlen(input);
  uint64_t bit_len = (uint64_t)ilen * 8;
  /* Padding */
  size_t padded = ilen + 1;
  while (padded % 64 != 56)
    padded++;
  padded += 8;
  uint8_t *msg = (uint8_t *)xmalloc(padded);
  memset(msg, 0, padded);
  memcpy(msg, input, ilen);
  msg[ilen] = 0x80;
  for (int i = 0; i < 8; i++)
    msg[padded - 1 - i] = (uint8_t)(bit_len >> (i * 8));
  uint32_t h[8] = {0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                   0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19};
  for (size_t off = 0; off < padded; off += 64) {
    uint32_t w[64];
    for (int i = 0; i < 16; i++)
      w[i] = ((uint32_t)msg[off + i * 4] << 24) |
             ((uint32_t)msg[off + i * 4 + 1] << 16) |
             ((uint32_t)msg[off + i * 4 + 2] << 8) | msg[off + i * 4 + 3];
    for (int i = 16; i < 64; i++) {
      uint32_t s0 = sha256_rotr(w[i - 15], 7) ^ sha256_rotr(w[i - 15], 18) ^
                    (w[i - 15] >> 3);
      uint32_t s1 = sha256_rotr(w[i - 2], 17) ^ sha256_rotr(w[i - 2], 19) ^
                    (w[i - 2] >> 10);
      w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    uint32_t a = h[0], b = h[1], c = h[2], d = h[3], e = h[4], f = h[5],
             g = h[6], hh = h[7];
    for (int i = 0; i < 64; i++) {
      uint32_t S1 = sha256_rotr(e, 6) ^ sha256_rotr(e, 11) ^ sha256_rotr(e, 25);
      uint32_t ch = (e & f) ^ ((~e) & g);
      uint32_t t1 = hh + S1 + ch + sha256_K[i] + w[i];
      uint32_t S0 = sha256_rotr(a, 2) ^ sha256_rotr(a, 13) ^ sha256_rotr(a, 22);
      uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
      uint32_t t2 = S0 + maj;
      hh = g;
      g = f;
      f = e;
      e = d + t1;
      d = c;
      c = b;
      b = a;
      a = t1 + t2;
    }
    h[0] += a;
    h[1] += b;
    h[2] += c;
    h[3] += d;
    h[4] += e;
    h[5] += f;
    h[6] += g;
    h[7] += hh;
  }
  xfree(msg);
  char *out = (char *)xmalloc(65);
  snprintf(out, 65, "%08x%08x%08x%08x%08x%08x%08x%08x", h[0], h[1], h[2], h[3],
           h[4], h[5], h[6], h[7]);
  return out;
}

char *iris_hex_encode(const char *input) {
  if (!input) {
    char *e = (char *)xmalloc(1);
    e[0] = '\0';
    return e;
  }
  size_t len = strlen(input);
  char *r = (char *)xmalloc(len * 2 + 1);
  for (size_t i = 0; i < len; i++)
    snprintf(r + i * 2, 3, "%02x", (unsigned char)input[i]);
  r[len * 2] = '\0';
  return r;
}

/* The bytes that hex text stands for; "" when it is not pairs of hex digits. */
char *iris_hex_decode(const char *input) {
  char *bytes = input ? iris_tx_hex_decode(input, strlen(input)) : NULL;
  return bytes ? bytes : xstrdup("");
}

/* -- Deque (reuses IrisList) -- */

IrisList *iris_deque_new(void) { return iris_list_new(); }

IrisList *iris_deque_push_front(IrisList *dq, int64_t val) {
  if (!dq)
    return dq;
  iris_list_ensure_boxed(dq);
  iris_tx_record_list(dq);
  IrisVal *boxed = iris_box_i64(val);
  /* shift elements right */
  if (dq->len >= dq->cap) {
    dq->cap = dq->cap ? dq->cap * 2 : 8;
    dq->data = (IrisVal **)xrealloc(dq->data, sizeof(IrisVal *) * dq->cap);
  }
  memmove(dq->data + 1, dq->data, sizeof(IrisVal *) * dq->len);
  iris_retain(boxed);
  dq->data[0] = boxed;
  dq->len++;
  return dq;
}

IrisList *iris_deque_push_back(IrisList *dq, int64_t val) {
  iris_list_push(dq, iris_box_i64(val));
  return dq;
}

int64_t iris_deque_pop_front(IrisList *dq) {
  if (!dq || dq->len == 0)
    return 0;
  iris_list_ensure_boxed(dq);
  iris_tx_record_list(dq);
  IrisVal *v = dq->data[0];
  memmove(dq->data, dq->data + 1, sizeof(IrisVal *) * (dq->len - 1));
  dq->len--;
  int64_t res = v ? v->i64 : 0;
  if (v)
    iris_release(v);
  return res;
}

int64_t iris_deque_pop_back(IrisList *dq) {
  if (!dq || dq->len == 0)
    return 0;
  iris_list_ensure_boxed(dq);
  iris_tx_record_list(dq);
  IrisVal *v = dq->data[--dq->len];
  int64_t res = v ? v->i64 : 0;
  if (v)
    iris_release(v);
  return res;
}

int64_t iris_deque_len(IrisList *dq) { return dq ? (int64_t)dq->len : 0; }

int64_t iris_deque_front(IrisList *dq) {
  if (!dq || dq->len == 0)
    return 0;
  iris_list_ensure_boxed(dq);
  IrisVal *v = dq->data[0];
  return v ? v->i64 : 0;
}

int64_t iris_deque_back(IrisList *dq) {
  if (!dq || dq->len == 0)
    return 0;
  iris_list_ensure_boxed(dq);
  IrisVal *v = dq->data[dq->len - 1];
  return v ? v->i64 : 0;
}

/* -- BitSet (backed by IrisList of i64 words) -- */

IrisList *iris_bitset_new(int64_t nbits) {
  (void)nbits;
  return iris_list_new();
}

/* A bit position: a negative one is an index error, as in the
 * interpreter. It indexed `data[-1]` (or shifted by a negative count). */
static void iris_bitset_check(IrisList *bs, int64_t pos) {
  if (pos < 0) {
    iris_runtime_error("E0403",
                       "index %" PRId64 " is out of bounds for length %zu",
                       pos, bs ? bs->len * 64 : (size_t)0);
    iris_fatal();
  }
}

/* Write a word of the set. Outside a transaction the word's box is
 * overwritten, as `iris_list_set` does: releasing the old box and storing
 * a new one left the old one allocated (16 bytes a call, known-issues
 * #161). */
static void iris_bitset_store(IrisList *bs, int64_t word_idx, int64_t value) {
  IrisVal *w = bs->data[word_idx];
  if (w && !iris_tx_top) {
    w->i64 = value;
    return;
  }
  IrisVal *box = iris_box_i64(value);
  iris_list_set(bs, word_idx, box);
  iris_release(box);
}

IrisList *iris_bitset_set(IrisList *bs, int64_t pos) {
  if (!bs)
    return bs;
  iris_bitset_check(bs, pos);
  iris_list_ensure_boxed(bs);
  iris_tx_record_list(bs);
  int64_t word_idx = pos / 64;
  int64_t bit_idx = pos % 64;
  while ((int64_t)bs->len <= word_idx) {
    iris_list_push(bs, iris_box_i64(0));
  }
  IrisVal *w = bs->data[word_idx];
  int64_t wv = w ? w->i64 : 0;
  iris_bitset_store(bs, word_idx, wv | (int64_t)(1ULL << bit_idx));
  return bs;
}

int iris_bitset_get(IrisList *bs, int64_t pos) {
  if (!bs)
    return 0;
  iris_bitset_check(bs, pos);
  iris_list_ensure_boxed(bs);
  int64_t word_idx = pos / 64;
  int64_t bit_idx = pos % 64;
  if (word_idx >= (int64_t)bs->len)
    return 0;
  IrisVal *w = bs->data[word_idx];
  int64_t wv = w ? w->i64 : 0;
  return (wv >> bit_idx) & 1;
}

int64_t iris_bitset_count(IrisList *bs) {
  if (!bs)
    return 0;
  iris_list_ensure_boxed(bs);
  int64_t count = 0;
  for (size_t i = 0; i < bs->len; i++) {
    IrisVal *w = bs->data[i];
    if (w) {
      uint64_t v = (uint64_t)w->i64;
      /* popcount via Kernighan trick */
      while (v) {
        v &= v - 1;
        count++;
      }
    }
  }
  return count;
}

IrisList *iris_bitset_clear(IrisList *bs, int64_t pos) {
  if (!bs)
    return bs;
  iris_bitset_check(bs, pos);
  iris_list_ensure_boxed(bs);
  iris_tx_record_list(bs);
  int64_t word_idx = pos / 64;
  int64_t bit_idx = pos % 64;
  if (word_idx < (int64_t)bs->len) {
    IrisVal *w = bs->data[word_idx];
    int64_t wv = w ? w->i64 : 0;
    iris_bitset_store(bs, word_idx, wv & ~(int64_t)(1ULL << bit_idx));
  }
  return bs;
}

/* -- FFI -- */

#ifdef _WIN32
static int iris_win_is_bare_name(const char *path) {
  return path && *path && !strchr(path, '/') && !strchr(path, '\\') &&
         !strchr(path, ':');
}

static void *iris_win_try_exe_subdirs(const char *name) {
  if (!iris_win_is_bare_name(name))
    return NULL;
  char exe_dir[4096];
  if (!GetModuleFileNameA(NULL, exe_dir, 4096))
    return NULL;
  char *slash = strrchr(exe_dir, '\\');
  char *fwd = strrchr(exe_dir, '/');
  if (fwd && (!slash || fwd > slash))
    slash = fwd;
  if (!slash)
    return NULL;
  *slash = '\0';
  static const char *const subdirs[] = {"", "\\debug", "\\release"};
  for (size_t i = 0; i < sizeof(subdirs) / sizeof(subdirs[0]); i++) {
    char candidate[4096];
    int written = snprintf(candidate, sizeof(candidate), "%s%s\\%s", exe_dir,
                           subdirs[i], name);
    if (written > 0 && (size_t)written < sizeof(candidate) &&
        GetFileAttributesA(candidate) != INVALID_FILE_ATTRIBUTES) {
      void *h = (void *)LoadLibraryExA(
          candidate, NULL, 0x00000008 /* LOAD_WITH_ALTERED_SEARCH_PATH */);
      if (h)
        return h;
    }
  }
  return NULL;
}

static int iris_win_dll_exists(const char *path) {
  if (!path || !*path)
    return 0;
  if (GetFileAttributesA(path) != INVALID_FILE_ATTRIBUTES)
    return 1;
  if (iris_win_is_bare_name(path))
    return win_on_path(path, ".dll") != 0;
  return 0;
}
#endif

void *iris_ffi_open(const char *path) {
  iris_sandbox_require_ffi(path ? path : "<self>");
  if (!path || !*path)
    return NULL;
#ifdef _WIN32
  // Automatically inject known dependency paths to PATH for LoadLibrary search.
  // ROS 2 is not among them: the ROS 2 bridge needs a sourced ROS 2
  // environment (or the ROS 2 bin directory on PATH) and finds the rest of
  // its install itself.
  static int paths_injected = 0;
  if (!paths_injected) {
    paths_injected = 1;

    /* After the user's own: anyone may create a folder in C:\\. */
    const char *path_now = getenv("PATH");
    static const char more[] = ";C:\\onnxruntime\\lib;C:\\tensorflow\\lib;"
                               "C:\\libtorch\\lib;C:\\openblas\\bin";
    if (path_now && *path_now) {
      size_t len = strlen(path_now) + sizeof more;
      char *longer = (char *)xmalloc(len);
      snprintf(longer, len, "%s%s", path_now, more);
      _putenv_s("PATH", longer);
      xfree(longer);
    }
  }

  void *h = (void *)LoadLibraryA(path);
  DWORD err = h ? 0 : GetLastError();
  if (!h)
    h = iris_win_try_exe_subdirs(path);
  /* Match Unix dlopen(): stay silent on non-existent candidate probes (126). */
  if (!h && (err != ERROR_MOD_NOT_FOUND || iris_win_dll_exists(path))) {
    fprintf(stderr,
            "[iris_runtime] LoadLibraryA(\"%s\") failed with error code: %lu\n",
            path, (unsigned long)err);
  }
  return h;
#elif defined(__unix__) || defined(__APPLE__)
  return dlopen(path, RTLD_LAZY);
#else
  return NULL;
#endif
}

int64_t iris_ffi_call(void *handle, const char *func_name) {
  iris_sandbox_require_ffi_enabled();
  if (!handle || !func_name)
    return -1;
#ifdef _WIN32
  typedef int64_t (*fn_t)(void);
  fn_t f = (fn_t)GetProcAddress((HMODULE)handle, func_name);
  if (!f)
    return -1;
  return f();
#elif defined(__unix__) || defined(__APPLE__)
  typedef int64_t (*fn_t)(void);
  fn_t f = (fn_t)dlsym(handle, func_name);
  if (!f)
    return -1;
  return f();
#else
  return -1;
#endif
}

int iris_ffi_close(void *handle) {
  iris_sandbox_require_ffi_enabled();
  if (!handle)
    return 0;
#ifdef _WIN32
  return FreeLibrary((HMODULE)handle) ? 1 : 0;
#elif defined(__unix__) || defined(__APPLE__)
  return dlclose(handle) == 0 ? 1 : 0;
#else
  return 0;
#endif
}

/* -- Expanded C FFI with typed arguments -- */

static void *ffi_get_sym(void *handle, const char *func_name) {
  iris_sandbox_require_ffi_enabled();
  if (!handle || !func_name)
    return NULL;
#ifdef _WIN32
  return (void *)GetProcAddress((HMODULE)handle, func_name);
#elif defined(__unix__) || defined(__APPLE__)
  return dlsym(handle, func_name);
#else
  return NULL;
#endif
}

/* The most arguments that a call can pass. Every call passes this many: the
 * caller owns the stack, so those a function does not take do no harm. */
#define FFI_MOST 24
#define FFI_REST(I) I, I, I, I, I, I, I, I, I, I, I, I, I, I, I, I, I, I, I, I
#define FFI_REST_OF(a)                                                         \
  a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13], a[14],       \
      a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23]
/* `f` for whole arguments, which gives an `R`. */
#define FFI_WHOLE(R, f, a)                                                     \
  ((R(*)(int64_t, int64_t, int64_t, int64_t, FFI_REST(int64_t)))f)(            \
      a[0], a[1], a[2], a[3], FFI_REST_OF(a))

static int64_t ffi_dispatch_i64(void *f, const int64_t *args, int n) {
  int64_t a[FFI_MOST] = {0};
  if (!f || n < 0 || n > FFI_MOST)
    return -1;
  memcpy(a, args, (size_t)n * sizeof(int64_t));
  return FFI_WHOLE(int64_t, f, a);
}

int64_t iris_ffi_call_i64(void *handle, const char *func_name, int64_t *args,
                          int nargs) {
  void *sym = ffi_get_sym(handle, func_name);
  return ffi_dispatch_i64(sym, args, nargs);
}

int64_t iris_ffi_call_args(void *handle, const char *func_name, int64_t *args,
                           int nargs) {
  return iris_ffi_call_i64(handle, func_name, args, nargs);
}

/* Whether the library has a function of this name. The calls above give -1,
 * 0.0 or "" for a missing one, which a real function may give as well. */
int iris_ffi_has(void *handle, const char *func_name) {
  return ffi_get_sym(handle, func_name) != NULL;
}

/* A `double` comes back in a register of its own. */
static double ffi_dispatch_f64(void *f, const int64_t *args, int n) {
  int64_t a[FFI_MOST] = {0};
  if (!f || n < 0 || n > FFI_MOST)
    return 0.0;
  memcpy(a, args, (size_t)n * sizeof(int64_t));
  return FFI_WHOLE(double, f, a);
}

double iris_ffi_call_f64(void *handle, const char *func_name, int64_t *args,
                         int nargs) {
  void *sym = ffi_get_sym(handle, func_name);
  return ffi_dispatch_f64(sym, args, nargs);
}

const char *iris_ffi_call_str(void *handle, const char *func_name,
                              int64_t *args, int nargs) {
  void *sym = ffi_get_sym(handle, func_name);
  if (!sym || nargs < 0 || nargs > FFI_MOST)
    return "";
  /* A pointer comes back in the integer return register. */
  int64_t r = ffi_dispatch_i64(sym, args, nargs);
  return r ? (const char *)(intptr_t)r : "";
}

/* Returns 0: the builtin gives back an `i64`, and returning nothing left
 * native code reading a stale register. */
int64_t iris_ffi_call_void(void *handle, const char *func_name, int64_t *args,
                           int nargs) {
  void *sym = ffi_get_sym(handle, func_name);
  (void)ffi_dispatch_i64(sym, args, nargs);
  return 0;
}

/* What a call through `iris_ffi_call_cell` gives back. */
enum {
  FFI_GIVES_NOTHING = 0,
  FFI_GIVES_I64 = 1,
  FFI_GIVES_I32 = 2, /* the upper half of the register is undefined */
  FFI_GIVES_F64 = 3,
  FFI_GIVES_F32 = 4,
  FFI_GIVES_BOOL = 5 /* only the lowest byte is defined */
};

/* Calls `f` with `n` arguments, each the 8 bytes of one slot. Bit i of `reals`
 * says that argument i is a `double` or `float` (then in the low half of its
 * slot), which C passes in another kind of register. Returns 0 when these
 * arguments cannot be passed. */
static int ffi_dispatch_mixed(void *f, const int64_t *slots, int n,
                              int64_t reals, int gives, int64_t *out) {
  typedef int64_t I;
  typedef double D;
  I a[FFI_MOST] = {0};
  D d[FFI_MOST];
  memcpy(a, slots, (size_t)n * sizeof(int64_t));
  memcpy(d, a, sizeof d);
  I whole = 0;
  D real = 0.0;
  float half = 0.0f;
#if defined(__wasm__)
  (void)f, (void)reals, (void)gives, (void)out;
  return 0;
#elif defined(_WIN32)
  /* The place of an argument decides its register: the first four are in the
   * integer or the floating register of that place, all others on the stack in
   * slots of 8 bytes, whatever their type. More arguments than the function
   * takes do no harm, because the caller owns the stack. */
#define FFI_AS(R, A, B, C, E) ((R(*)(A, B, C, E, FFI_REST(I)))f)
#define FFI_16(R, to)                                                          \
  switch (reals & 15) {                                                        \
  case 0: to = FFI_AS(R, I, I, I, I)(a[0], a[1], a[2], a[3], FFI_REST_OF(a)); break; \
  case 1: to = FFI_AS(R, D, I, I, I)(d[0], a[1], a[2], a[3], FFI_REST_OF(a)); break; \
  case 2: to = FFI_AS(R, I, D, I, I)(a[0], d[1], a[2], a[3], FFI_REST_OF(a)); break; \
  case 3: to = FFI_AS(R, D, D, I, I)(d[0], d[1], a[2], a[3], FFI_REST_OF(a)); break; \
  case 4: to = FFI_AS(R, I, I, D, I)(a[0], a[1], d[2], a[3], FFI_REST_OF(a)); break; \
  case 5: to = FFI_AS(R, D, I, D, I)(d[0], a[1], d[2], a[3], FFI_REST_OF(a)); break; \
  case 6: to = FFI_AS(R, I, D, D, I)(a[0], d[1], d[2], a[3], FFI_REST_OF(a)); break; \
  case 7: to = FFI_AS(R, D, D, D, I)(d[0], d[1], d[2], a[3], FFI_REST_OF(a)); break; \
  case 8: to = FFI_AS(R, I, I, I, D)(a[0], a[1], a[2], d[3], FFI_REST_OF(a)); break; \
  case 9: to = FFI_AS(R, D, I, I, D)(d[0], a[1], a[2], d[3], FFI_REST_OF(a)); break; \
  case 10: to = FFI_AS(R, I, D, I, D)(a[0], d[1], a[2], d[3], FFI_REST_OF(a)); break; \
  case 11: to = FFI_AS(R, D, D, I, D)(d[0], d[1], a[2], d[3], FFI_REST_OF(a)); break; \
  case 12: to = FFI_AS(R, I, I, D, D)(a[0], a[1], d[2], d[3], FFI_REST_OF(a)); break; \
  case 13: to = FFI_AS(R, D, I, D, D)(d[0], a[1], d[2], d[3], FFI_REST_OF(a)); break; \
  case 14: to = FFI_AS(R, I, D, D, D)(a[0], d[1], d[2], d[3], FFI_REST_OF(a)); break; \
  default: to = FFI_AS(R, D, D, D, D)(d[0], d[1], d[2], d[3], FFI_REST_OF(a)); break; \
  }
  if (gives == FFI_GIVES_F64) {
    FFI_16(D, real)
  } else if (gives == FFI_GIVES_F32) {
    FFI_16(float, half)
  } else {
    FFI_16(I, whole)
  }
#undef FFI_16
#undef FFI_AS
#else
  /* Whole and real arguments are counted apart, so their order does not matter
   * as long as all of them fit into registers: 6 (8 on 64-bit ARM) and 8. Only
   * whole ones may go on to the stack, in their order. */
  if (reals == 0 && gives != FFI_GIVES_F64 && gives != FFI_GIVES_F32) {
    whole = ffi_dispatch_i64(f, a, n);
  } else if (reals == 0 && gives == FFI_GIVES_F64) {
    real = ffi_dispatch_f64(f, a, n);
  } else if (reals == 0) {
    half = FFI_WHOLE(float, f, a);
  } else {
    I w[8] = {0};
    D r[8] = {0};
    int nw = 0, nr = 0;
#if defined(__aarch64__)
    const int most = 8;
#define FFI_REGS(R)                                                            \
  ((R(*)(I, I, I, I, I, I, I, I, D, D, D, D, D, D, D, D))f)(                   \
      w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7], r[0], r[1], r[2], r[3],  \
      r[4], r[5], r[6], r[7])
#else
    const int most = 6;
#define FFI_REGS(R)                                                            \
  ((R(*)(I, I, I, I, I, I, D, D, D, D, D, D, D, D))f)(                         \
      w[0], w[1], w[2], w[3], w[4], w[5], r[0], r[1], r[2], r[3], r[4], r[5],  \
      r[6], r[7])
#endif
    for (int i = 0; i < n; i++) {
      if ((reals >> i) & 1) {
        if (nr == 8)
          return 0;
        r[nr++] = d[i];
      } else {
        if (nw == most)
          return 0;
        w[nw++] = a[i];
      }
    }
    if (gives == FFI_GIVES_F64)
      real = FFI_REGS(D);
    else if (gives == FFI_GIVES_F32)
      half = FFI_REGS(float);
    else
      whole = FFI_REGS(I);
#undef FFI_REGS
  }
#endif
#if !defined(__wasm__)
  if (gives == FFI_GIVES_F32)
    real = (double)half;
  if (gives == FFI_GIVES_F64 || gives == FFI_GIVES_F32)
    memcpy(out, &real, sizeof real);
  else if (gives == FFI_GIVES_I32)
    *out = (int64_t)(int32_t)whole;
  else if (gives == FFI_GIVES_BOOL)
    *out = (whole & 0xFF) != 0;
  else
    *out = gives == FFI_GIVES_NOTHING ? 0 : whole;
  return 1;
#endif
}

/* The calls above, when some arguments are `double` or `float`: the compiler
 * knows which, and sets their bits in `reals`. */
int64_t iris_ffi_call_reals_i64(void *handle, const char *func_name,
                                int64_t *args, int nargs, int64_t reals) {
  int64_t out = -1;
  void *sym = ffi_get_sym(handle, func_name);
  if (!sym || nargs < 0 || nargs > 12 ||
      !ffi_dispatch_mixed(sym, args, nargs, reals, FFI_GIVES_I64, &out))
    return -1;
  return out;
}

double iris_ffi_call_reals_f64(void *handle, const char *func_name,
                               int64_t *args, int nargs, int64_t reals) {
  int64_t bits = 0;
  double out = 0.0;
  void *sym = ffi_get_sym(handle, func_name);
  if (sym && nargs >= 0 && nargs <= 12 &&
      ffi_dispatch_mixed(sym, args, nargs, reals, FFI_GIVES_F64, &bits))
    memcpy(&out, &bits, sizeof out);
  return out;
}

const char *iris_ffi_call_reals_str(void *handle, const char *func_name,
                                    int64_t *args, int nargs, int64_t reals) {
  int64_t text = 0;
  void *sym = ffi_get_sym(handle, func_name);
  if (!sym || nargs < 0 || nargs > 12 ||
      !ffi_dispatch_mixed(sym, args, nargs, reals, FFI_GIVES_I64, &text))
    return "";
  return text ? (const char *)(intptr_t)text : "";
}

int64_t iris_ffi_call_reals_void(void *handle, const char *func_name,
                                 int64_t *args, int nargs, int64_t reals) {
  int64_t out = 0;
  void *sym = ffi_get_sym(handle, func_name);
  if (sym && nargs >= 0 && nargs <= 12)
    (void)ffi_dispatch_mixed(sym, args, nargs, reals, FFI_GIVES_NOTHING, &out);
  return 0;
}

/* ---- FFI out-parameter cells -------------------------------------------
 *
 * A great many C functions return their result through a pointer argument:
 *
 *     int64_t iris_rcl_take_twist(int64_t sub, double* out);   // writes 6
 * doubles int64_t iris_rcl_take_string(int64_t sub, char* buf, int32_t max);
 *
 * IRIS could not call any of those. `ffi_dispatch_i64` already passes an array
 * of int64 slots, and on every supported target a pointer fits in one -- so the
 * missing piece was never the calling convention. It was that IRIS had no way
 * to own a piece of memory and name its address.
 *
 * These give it one. `iris_ffi_out_new` returns the address of a zeroed block
 * as an int64, which is passed straight through as an ordinary argument; the
 * typed readers then pull values back out. Indexed reads matter because a
 * single out-pointer often receives several values (a Twist is six doubles).
 *
 * Ownership is explicit: the caller frees. That is deliberate -- these cells
 * are handed to foreign code, so tying them to the refcounting GC would mean
 * reasoning about a lifetime the GC cannot see.
 */

/* Every cell carries a 16-byte header immediately before the address handed
 * out: a magic word and the payload length.
 *
 * That buys two properties the interpreter already had, and the two backends
 * must agree or a policy behaves differently under `--emit eval` than in a
 * built binary. Bounds are checked on every read, so an out-param the callee
 * did not fill returns zero rather than garbage; and `out_free` is idempotent,
 * because the magic is cleared on release and a second free sees it gone.
 *
 * Idempotence is not a nicety here: the error path of a foreign call typically
 * frees on the way out, and a double free was corrupting the heap
 * (exit 0xC0000409) where the interpreter simply ignored it.
 *
 * 16 bytes keeps the payload 16-byte aligned, which is enough for any scalar a
 * C ABI will write through an out-pointer. */
/* Live FFI out-cells are tracked in a side table rather than an in-band header
 * so that `iris_cell_len` and idempotent `iris_ffi_out_free` never dereference
 * a pointer after `free()` (which would be a heap-use-after-free under ASan).
 */
#define IRIS_FFI_CELLS_INLINE_CAP 1024

typedef struct {
  int64_t cell;
  uint64_t len;
} IrisFfiCellEntry;

/* The table belongs to all threads. Each thread remembers the last cell that it
 * found, so reading one cell many times needs neither the lock nor a search.
 * `g_ffi_cells_turn` changes whenever a cell is freed, which makes every thread
 * forget. */
static pthread_mutex_t g_ffi_cells_mu = PTHREAD_MUTEX_INITIALIZER;
static IrisFfiCellEntry g_ffi_cells_inline[IRIS_FFI_CELLS_INLINE_CAP];
static IrisFfiCellEntry *g_ffi_cells = g_ffi_cells_inline;
static size_t g_ffi_cells_len = 0;
static size_t g_ffi_cells_cap = IRIS_FFI_CELLS_INLINE_CAP;
static int64_t g_ffi_cells_turn = 1;
static IRIS_THREAD_LOCAL IrisFfiCellEntry t_ffi_cell;
static IRIS_THREAD_LOCAL int64_t t_ffi_cell_turn;

int64_t iris_ffi_out_new(int64_t nbytes) {
  if (nbytes <= 0)
    return 0;
  unsigned char *ptr = (unsigned char *)calloc(1, (size_t)nbytes);
  if (!ptr)
    return 0;
  int64_t cell = (int64_t)(intptr_t)ptr;
  pthread_mutex_lock(&g_ffi_cells_mu);
  if (g_ffi_cells_len == g_ffi_cells_cap) {
    size_t new_cap = g_ffi_cells_cap * 2;
    IrisFfiCellEntry *next =
        (IrisFfiCellEntry *)malloc(new_cap * sizeof(IrisFfiCellEntry));
    if (!next) {
      pthread_mutex_unlock(&g_ffi_cells_mu);
      free(ptr);
      return 0;
    }
    memcpy(next, g_ffi_cells, g_ffi_cells_len * sizeof(IrisFfiCellEntry));
    if (g_ffi_cells != g_ffi_cells_inline)
      free(g_ffi_cells);
    g_ffi_cells = next;
    g_ffi_cells_cap = new_cap;
  }
  g_ffi_cells[g_ffi_cells_len].cell = cell;
  g_ffi_cells[g_ffi_cells_len].len = (uint64_t)nbytes;
  g_ffi_cells_len++;
  pthread_mutex_unlock(&g_ffi_cells_mu);
  return cell;
}

/* Returns the payload length, or 0 if `cell` is not a live cell. */
static uint64_t iris_cell_len(int64_t cell) {
  if (!cell)
    return 0;
  int64_t turn = iris_atom_load_i64(&g_ffi_cells_turn);
  if (t_ffi_cell.cell == cell && t_ffi_cell_turn == turn)
    return t_ffi_cell.len;
  uint64_t len = 0;
  pthread_mutex_lock(&g_ffi_cells_mu);
  for (size_t i = g_ffi_cells_len; i > 0; i--) {
    if (g_ffi_cells[i - 1].cell == cell) {
      len = g_ffi_cells[i - 1].len;
      t_ffi_cell = g_ffi_cells[i - 1];
      t_ffi_cell_turn = iris_atom_load_i64(&g_ffi_cells_turn);
      break;
    }
  }
  pthread_mutex_unlock(&g_ffi_cells_mu);
  return len;
}

/* Whether the whole element `index` of `size` bytes lies in the cell. */
static int iris_cell_has(int64_t cell, int64_t index, uint64_t size) {
  uint64_t len = iris_cell_len(cell);
  return index >= 0 && (uint64_t)index < len / size;
}

int64_t iris_ffi_out_free(int64_t cell) {
  if (!cell)
    return 0;
  int found = 0;
  pthread_mutex_lock(&g_ffi_cells_mu);
  for (size_t i = g_ffi_cells_len; i > 0; i--) {
    if (g_ffi_cells[i - 1].cell == cell) {
      g_ffi_cells[i - 1] = g_ffi_cells[g_ffi_cells_len - 1];
      g_ffi_cells_len--;
      if (g_ffi_cells_len == 0 && g_ffi_cells != g_ffi_cells_inline) {
        free(g_ffi_cells);
        g_ffi_cells = g_ffi_cells_inline;
        g_ffi_cells_cap = IRIS_FFI_CELLS_INLINE_CAP;
      }
      iris_atom_add_i64(&g_ffi_cells_turn, 1);
      found = 1;
      break;
    }
  }
  pthread_mutex_unlock(&g_ffi_cells_mu);
  if (found) /* otherwise it was freed already */
    free((void *)(intptr_t)cell);
  return 0;
}

/* Calls a function with `count` arguments, which lie in the first 8-byte slots
 * of `cell`; the result replaces the first slot. For `reals` and `gives` see
 * `ffi_dispatch_mixed`. Returns 0 when it was called, 1 when the library has no
 * such function, 2 when the arguments cannot be passed. */
int64_t iris_ffi_call_cell(void *handle, const char *func_name, int64_t cell,
                           int64_t count, int64_t reals, int64_t gives) {
  void *sym = ffi_get_sym(handle, func_name);
  if (!sym)
    return 1;
  if (count < 0 || count > FFI_MOST || gives < FFI_GIVES_NOTHING ||
      gives > FFI_GIVES_BOOL || !iris_cell_has(cell, count ? count - 1 : 0, 8))
    return 2;
  int64_t result = 0;
  if (!ffi_dispatch_mixed(sym, (const int64_t *)(intptr_t)cell, (int)count,
                          reals & ((1 << count) - 1), (int)gives, &result))
    return 2;
  /* The function may have freed the cell. */
  if (iris_cell_has(cell, 0, 8))
    memcpy((void *)(intptr_t)cell, &result, 8);
  return 0;
}

int64_t iris_ffi_out_len(int64_t cell) { return (int64_t)iris_cell_len(cell); }

int64_t iris_ffi_out_sizeof_f64(void) { return (int64_t)sizeof(double); }
int64_t iris_ffi_out_sizeof_i64(void) { return (int64_t)sizeof(int64_t); }

double iris_ffi_out_get_f64(int64_t cell, int64_t index) {
  if (!iris_cell_has(cell, index, sizeof(double)))
    return 0.0;
  return ((double *)(intptr_t)cell)[index];
}

int64_t iris_ffi_out_get_i64(int64_t cell, int64_t index) {
  if (!iris_cell_has(cell, index, sizeof(int64_t)))
    return 0;
  return ((int64_t *)(intptr_t)cell)[index];
}

int32_t iris_ffi_out_get_i32(int64_t cell, int64_t index) {
  if (!iris_cell_has(cell, index, sizeof(int32_t)))
    return 0;
  return ((int32_t *)(intptr_t)cell)[index];
}

/* Read the cell as a NUL-terminated string, bounded by the payload length so an
 * unterminated buffer cannot run off the end. Returns a fresh copy, so the cell
 * may be freed immediately afterwards. */
char *iris_ffi_out_get_str(int64_t cell) {
  uint64_t len = iris_cell_len(cell);
  if (!len)
    return xstrdup("");
  const char *p = (const char *)(intptr_t)cell;
  uint64_t n = 0;
  while (n < len && p[n] != 0)
    n++;
  char *out = (char *)xmalloc((size_t)n + 1);
  memcpy(out, p, (size_t)n);
  out[n] = 0;
  return out;
}

int64_t iris_ffi_out_get_i32_i64(int64_t cell, int64_t index) {
  if (!cell || index < 0)
    return 0;
  uint64_t len = iris_cell_len(cell);
  uint64_t idx = (uint64_t)index;
  if (idx > UINT64_MAX / 4 || idx * 4 > len || len - idx * 4 < 4)
    return 0;
  int32_t v = 0;
  memcpy(&v, (const unsigned char *)(intptr_t)cell + (size_t)(idx * 4), 4);
  return (int64_t)v;
}

double iris_ffi_out_get_f32(int64_t cell, int64_t index) {
  if (!cell || index < 0)
    return 0.0;
  uint64_t len = iris_cell_len(cell);
  uint64_t idx = (uint64_t)index;
  if (idx > UINT64_MAX / 4 || idx * 4 > len || len - idx * 4 < 4)
    return 0.0;
  float v = 0.0f;
  memcpy(&v, (const unsigned char *)(intptr_t)cell + (size_t)(idx * 4), 4);
  return (double)v;
}

int64_t iris_ffi_out_get_u8(int64_t cell, int64_t byte_offset) {
  if (!cell || byte_offset < 0)
    return 0;
  uint64_t len = iris_cell_len(cell);
  if ((uint64_t)byte_offset >= len)
    return 0;
  return (int64_t)((const unsigned char *)(intptr_t)cell)[(size_t)byte_offset];
}

char *iris_ffi_out_get_str_range(int64_t cell, int64_t byte_offset,
                                 int64_t byte_len) {
  uint64_t len = iris_cell_len(cell);
  if (!len || byte_offset < 0 || byte_len <= 0 ||
      (uint64_t)byte_offset >= len) {
    return xstrdup("");
  }
  uint64_t avail = len - (uint64_t)byte_offset;
  uint64_t max_n = (uint64_t)byte_len < avail ? (uint64_t)byte_len : avail;
  const char *p = (const char *)(intptr_t)cell + (size_t)byte_offset;
  uint64_t n = 0;
  while (n < max_n && p[n] != 0)
    n++;
  char *out = (char *)xmalloc((size_t)n + 1);
  if (n > 0)
    memcpy(out, p, (size_t)n);
  out[n] = 0;
  return out;
}

int64_t iris_ffi_out_set_f64(int64_t cell, int64_t index, double v) {
  uint64_t len = iris_cell_len(cell);
  if (index < 0 || (uint64_t)index > UINT64_MAX / sizeof(double) ||
      (uint64_t)index * sizeof(double) > len ||
      len - (uint64_t)index * sizeof(double) < sizeof(double)) {
    return 0;
  }
  memcpy((unsigned char *)(intptr_t)cell + (size_t)index * sizeof(double), &v,
         sizeof(double));
  return 0;
}

int64_t iris_ffi_out_set_i64(int64_t cell, int64_t index, int64_t v) {
  uint64_t len = iris_cell_len(cell);
  if (index < 0 || (uint64_t)index > UINT64_MAX / sizeof(int64_t) ||
      (uint64_t)index * sizeof(int64_t) > len ||
      len - (uint64_t)index * sizeof(int64_t) < sizeof(int64_t)) {
    return 0;
  }
  memcpy((unsigned char *)(intptr_t)cell + (size_t)index * sizeof(int64_t), &v,
         sizeof(int64_t));
  return 0;
}

int64_t iris_ffi_out_set_i32(int64_t cell, int64_t index, int64_t v) {
  if (!cell || index < 0)
    return 0;
  uint64_t len = iris_cell_len(cell);
  uint64_t idx = (uint64_t)index;
  if (idx > UINT64_MAX / 4 || idx * 4 > len || len - idx * 4 < 4)
    return 0;
  int32_t v32 = (int32_t)v;
  memcpy((unsigned char *)(intptr_t)cell + (size_t)(idx * 4), &v32, 4);
  return 0;
}

int64_t iris_ffi_out_set_f32(int64_t cell, int64_t index, double v) {
  if (!cell || index < 0)
    return 0;
  uint64_t len = iris_cell_len(cell);
  uint64_t idx = (uint64_t)index;
  if (idx > UINT64_MAX / 4 || idx * 4 > len || len - idx * 4 < 4)
    return 0;
  float f = (float)v;
  memcpy((unsigned char *)(intptr_t)cell + (size_t)(idx * 4), &f, 4);
  return 0;
}

int64_t iris_ffi_out_set_u8(int64_t cell, int64_t byte_offset, int64_t v) {
  if (!cell || byte_offset < 0)
    return 0;
  uint64_t len = iris_cell_len(cell);
  if ((uint64_t)byte_offset >= len)
    return 0;
  ((unsigned char *)(intptr_t)cell)[(size_t)byte_offset] =
      (unsigned char)(v & 0xFF);
  return 0;
}

int64_t iris_ffi_out_write_bytes(int64_t cell, int64_t byte_offset,
                                 const char *data) {
  if (!cell || byte_offset < 0 || !data)
    return 0;
  uint64_t len = iris_cell_len(cell);
  if ((uint64_t)byte_offset >= len)
    return 0;
  uint64_t avail = len - (uint64_t)byte_offset;
  size_t slen = strlen(data);
  uint64_t n = (uint64_t)slen < avail ? (uint64_t)slen : avail;
  if (n > 0)
    memcpy((unsigned char *)(intptr_t)cell + (size_t)byte_offset, data,
           (size_t)n);
  return (int64_t)n;
}

/* -- Python FFI -- */

/* Python gets the code, the module and so on in variables of its environment: on
 * the command line, a quote in them would end the shell's. The interpreter runs
 * the same three programs (`src/interp/mod.rs`). */
#define PYTHON_TAKE "import os; exec(os.environ.pop('IRIS_PYTHON_RUN'))"

static const char python_eval_run[] =
    "import sys\n"
    "sys.stdout.write(str(eval(os.environ.pop('IRIS_PYTHON_CODE').strip())))\n";

static const char python_exec_run[] =
    "import sys\n"
    "code = os.environ.pop('IRIS_PYTHON_CODE')\n"
    "if os.path.isfile(code):\n"
    "    import runpy\n"
    "    sys.argv[0] = code\n"
    "    sys.path[0] = os.path.dirname(os.path.abspath(code))\n"
    "    runpy.run_path(code, run_name='__main__')\n"
    "else:\n"
    "    exec(code)\n";

static const char python_call_run[] =
    "import functools, importlib, importlib.util, sys, traceback\n"
    "module, func, arg = (os.environ.pop('IRIS_PYTHON_' + name)"
    " for name in ('CODE', 'FUNC', 'ARG'))\n"
    "try:\n"
    "    if os.path.isfile(module):\n"
    "        name = os.path.splitext(os.path.basename(module))[0]\n"
    "        spec = importlib.util.spec_from_file_location(name, module)\n"
    "        found = importlib.util.module_from_spec(spec)\n"
    "        spec.loader.exec_module(found)\n"
    "    else:\n"
    "        found = importlib.import_module(module)\n"
    "    out = str(functools.reduce(getattr, func.split('.'), found)(arg))\n"
    "except Exception:\n"
    "    out = 'error: ' + traceback.format_exc()\n"
    "sys.stdout.write(out)\n";

/* Runs one of the programs above: its output, or with `status` its exit code
 * (it prints to this program's output then). NULL or -1 without Python. */
static char *python_run(const char *run, const char *code, const char *func,
                        const char *arg, int64_t *status) {
  static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
  static const char *python = NULL;
  static const char *const names[] = {"IRIS_PYTHON_RUN", "IRIS_PYTHON_CODE",
                                      "IRIS_PYTHON_FUNC", "IRIS_PYTHON_ARG"};
  const char *values[] = {run, code, func, arg};
  iris_sandbox_require_ffi("python");
  iris_sandbox_require_process("python");
  char *text = NULL;
  if (status)
    *status = -1;
#if !defined(__wasm__)
  pthread_mutex_lock(&mu); /* the variables are the whole program's */
#ifdef _WIN32
  if (!python && system("python --version >nul 2>&1") == 0)
    python = "python";
  if (!python && system("python3 --version >nul 2>&1") == 0)
    python = "python3";
#else
  if (!python && system("python3 --version >/dev/null 2>&1") == 0)
    python = "python3";
  if (!python && system("python --version >/dev/null 2>&1") == 0)
    python = "python";
#endif
  char command[160];
  int ready = python != NULL;
  for (int i = 0; i < 4; i++)
    if (values[i])
      ready = ready && iris_env_put(names[i], values[i]);
  if (run)
    snprintf(command, sizeof command, "%s -X utf8 -c \"" PYTHON_TAKE "\"",
             python ? python : "");
  else
    snprintf(command, sizeof command, "%s --version", python ? python : "");
  if (ready && status) {
    fflush(stdout);
    int left = system(command);
#ifdef _WIN32
    *status = left;
#else
    *status = WIFEXITED(left) ? WEXITSTATUS(left) : -1;
#endif
  } else if (ready) {
    text = command_output(command);
  }
  for (int i = 0; i < 4; i++)
    if (values[i])
      iris_env_drop(names[i]);
  pthread_mutex_unlock(&mu);
#endif
  return text;
}

/* The value of a Python expression, as text. */
char *iris_python_eval(const char *code) {
  char *text = python_run(python_eval_run, code ? code : "", NULL, NULL, NULL);
  return text ? text : xstrdup("error: python not found");
}

/* Runs a Python file, or code: its exit code. */
int64_t iris_python_exec(const char *code_or_path) {
  int64_t status = -1;
  python_run(python_exec_run, code_or_path ? code_or_path : "", NULL, NULL,
             &status);
  return status;
}

/* What `func` of a module, or of a Python file, answers for the text `arg`. */
char *iris_python_call(const char *module, const char *func, const char *arg) {
  char *text = python_run(python_call_run, module ? module : "",
                          func ? func : "", arg ? arg : "", NULL);
  return text ? text : xstrdup("error: python not found");
}

char *iris_python_version(void) {
  char *text = python_run(NULL, NULL, NULL, NULL, NULL);
  if (!text)
    return xstrdup("Python not found");
  text[strcspn(text, "\r\n")] = '\0';
  return text;
}

/* -- Rust FFI (aliases for C FFI — Rust cdylibs export extern "C") -- */

void *iris_rust_lib_open(const char *path) { return iris_ffi_open(path); }
int64_t iris_rust_call_i64(void *h, const char *fn_name, int64_t *args, int n) {
  return iris_ffi_call_i64(h, fn_name, args, n);
}
double iris_rust_call_f64(void *h, const char *fn_name, int64_t *args, int n) {
  return iris_ffi_call_f64(h, fn_name, args, n);
}
int64_t iris_rust_call_void(void *h, const char *fn_name, int64_t *args,
                            int n) {
  return iris_ffi_call_void(h, fn_name, args, n);
}

/* -- Functional list ops (numeric) -- */

double iris_list_sum(IrisList *list) {
  if (!list)
    return 0.0;
  double s = 0.0;
  IrisVal spare;
  for (size_t i = 0; i < list->len; i++) {
    IrisVal *v = list_at(list, i, &spare);
    if (!v)
      continue;
    switch (v->tag) {
    case IRIS_TAG_I64:
      s += (double)v->i64;
      break;
    case IRIS_TAG_U64:
      s += (double)(uint64_t)v->i64;
      break;
    case IRIS_TAG_I32:
      s += (double)v->i32;
      break;
    case IRIS_TAG_F64:
      s += v->f64;
      break;
    case IRIS_TAG_F32:
      s += (double)v->f32;
      break;
    default:
      break;
    }
  }
  return s;
}

int64_t iris_list_min(IrisList *list) {
  if (!list || list->len == 0)
    return 0;
  int64_t m = INT64_MAX;
  IrisVal spare;
  for (size_t i = 0; i < list->len; i++) {
    IrisVal *v = list_at(list, i, &spare);
    if (v && v->tag == IRIS_TAG_I64 && v->i64 < m)
      m = v->i64;
  }
  return m;
}

int64_t iris_list_max(IrisList *list) {
  if (!list || list->len == 0)
    return 0;
  int64_t m = INT64_MIN;
  IrisVal spare;
  for (size_t i = 0; i < list->len; i++) {
    IrisVal *v = list_at(list, i, &spare);
    if (v && v->tag == IRIS_TAG_I64 && v->i64 > m)
      m = v->i64;
  }
  return m;
}

int64_t iris_list_index_of(IrisList *list, int64_t val) {
  if (!list)
    return -1;
  IrisVal spare;
  for (size_t i = 0; i < list->len; i++) {
    IrisVal *v = list_at(list, i, &spare);
    if (v && v->tag == IRIS_TAG_I64 && v->i64 == val)
      return (int64_t)i;
  }
  return -1;
}

int64_t iris_list_count(IrisList *list, int64_t val) {
  if (!list)
    return 0;
  int64_t c = 0;
  IrisVal spare;
  for (size_t i = 0; i < list->len; i++) {
    IrisVal *v = list_at(list, i, &spare);
    if (v && v->tag == IRIS_TAG_I64 && v->i64 == val)
      c++;
  }
  return c;
}

IrisList *iris_list_reverse(IrisList *list) {
  IrisList *r = iris_list_new();
  if (!list)
    return r;
  int kind = IRIS_READ_FLAG(&list->elem_kind);
  if (kind == 1 || kind == 2) { /* both take eight bytes */
    xfree(r);
    r = list_copy_numbers(list, 0, list->len);
    int64_t *a = (int64_t *)r->raw_data;
    for (size_t i = 0, j = r->len; i + 1 < j--; i++) {
      int64_t kept = a[i];
      a[i] = a[j];
      a[j] = kept;
    }
    return r;
  }
  for (size_t i = list->len; i > 0; i--) {
    if (kind == 3)
      iris_list_push_u8(r, ((const uint8_t *)list->raw_data)[i - 1]);
    else
      iris_list_push(r, list->data[i - 1]);
  }
  return r;
}

IrisList *iris_list_take(IrisList *list, int64_t n) {
  IrisList *r = iris_list_new();
  if (!list)
    return r;
  size_t take = (n < 0) ? 0 : ((size_t)n > list->len ? list->len : (size_t)n);
  if (list->elem_kind) {
    xfree(r);
    return list_copy_numbers(list, 0, take);
  }
  for (size_t i = 0; i < take; i++)
    iris_list_push(r, list->data[i]);
  return r;
}

IrisList *iris_list_drop(IrisList *list, int64_t n) {
  IrisList *r = iris_list_new();
  if (!list)
    return r;
  size_t start = (n < 0) ? 0 : ((size_t)n > list->len ? list->len : (size_t)n);
  if (list->elem_kind) {
    xfree(r);
    return list_copy_numbers(list, start, list->len);
  }
  for (size_t i = start; i < list->len; i++)
    iris_list_push(r, list->data[i]);
  return r;
}

/* -- Concurrency extras -- */

int64_t iris_thread_count(void) {
#ifdef _WIN32
  SYSTEM_INFO si;
  GetSystemInfo(&si);
  return (int64_t)si.dwNumberOfProcessors;
#elif defined(__unix__) || defined(__APPLE__)
  long n = sysconf(_SC_NPROCESSORS_ONLN);
  return n > 0 ? (int64_t)n : 1;
#else
  return 1;
#endif
}

/* ====================================================================
 * Reference-Counting Garbage Collector (Inline Header + Bacon-Rajan)
 * ==================================================================== */

/* The reference count of an object in the pool. Threads change it without a
 * lock; whoever takes the last reference away is alone with the object. */
static inline int64_t rc_add(IrisAllocHeader *hdr, int64_t by) {
  if (iris_mt_active())
    return iris_atom_add_i64(&hdr->rc, by);
  int64_t before = hdr->rc;
  hdr->rc = before + by;
  return before;
}

/* One reference more, unless the last one has gone. */
static inline int rc_add_if_any(IrisAllocHeader *hdr) {
  int64_t rc = iris_atom_load_i64(&hdr->rc);
  while (rc > 0) {
#if defined(_MSC_VER)
    int64_t seen = _InterlockedCompareExchange64((volatile LONG64 *)&hdr->rc,
                                                 rc + 1, rc);
    if (seen == rc)
      return 1;
    rc = seen;
#else
    if (__atomic_compare_exchange_n(&hdr->rc, &rc, rc + 1, 1, __ATOMIC_ACQ_REL,
                                    __ATOMIC_ACQUIRE))
      return 1;
#endif
  }
  return 0;
}

/* Bacon-Rajan cycle GC color codes. */
#define RC_COLOR_BLACK 0 /* live, not a candidate */
#define RC_COLOR_GRAY 1  /* possible cycle root */
#define RC_COLOR_WHITE 2 /* unreachable, collect me */

static pthread_mutex_t gc_roots_mu = PTHREAD_MUTEX_INITIALIZER;

/* Keep only live candidates while a long-running job defers scanning.
 * Update membership while a reference is held, before an address can be
 * reused. Never acquire an allocation lock while holding gc_roots_mu. */
static IrisAllocShard possible_roots;

static void gc_buffer_root(void *ptr, IrisAllocHeader *hdr) {
  pthread_mutex_lock(&gc_roots_mu);
  shard_add_locked(&possible_roots, ptr);
  HDR_SET(hdr->buffered, 1);
  pthread_mutex_unlock(&gc_roots_mu);
}

static void gc_unbuffer_root(void *ptr, IrisAllocHeader *hdr) {
  if (!HDR_READ(hdr->buffered))
    return;
  pthread_mutex_lock(&gc_roots_mu);
  shard_remove_locked(&possible_roots, ptr);
  HDR_SET(hdr->buffered, 0);
  pthread_mutex_unlock(&gc_roots_mu);
}

static void iris_gc_cycle_collect_impl(void);

void iris_register_native_drop(void *ptr, IrisNativeDropFn fn) {
  if (!ptr || !fn || (uintptr_t)ptr <= (uintptr_t)0xFFFF)
    return;
  IrisUiPool *pool = iris_active_ui_pool;
  /* Frame-pool allocations are reclaimed wholesale by the pool. Their fields
   * belong to the same pool, so a destructor must not release them early. */
  if (pool && iris_ui_pool_owns(pool, ptr))
    return;
#if !defined(__wasm__)
  if (slab_any()) {
    IrisAllocHeader *shdr = slab_lookup_hdr(ptr);
    if (shdr) {
      shdr->drop_fn = fn;
      return;
    }
  }
#endif
  ensure_alloc_shards();
  IrisAllocShard *s = &alloc_shards[alloc_shard_idx(ptr)];
  shard_lock(s);
  if (shard_contains_locked(s, ptr)) {
    iris_hdr(ptr)->drop_fn = fn;
  }
  shard_unlock(s);
}

void iris_forget_native_drop(void *ptr) {
  if (!ptr || (uintptr_t)ptr <= (uintptr_t)0xFFFF)
    return;
#if !defined(__wasm__)
  if (slab_any()) {
    IrisAllocHeader *shdr = slab_lookup_hdr(ptr);
    if (shdr) {
      shdr->drop_fn = NULL;
      return;
    }
  }
#endif
  ensure_alloc_shards();
  IrisAllocShard *s = &alloc_shards[alloc_shard_idx(ptr)];
  shard_lock(s);
  if (shard_contains_locked(s, ptr)) {
    iris_hdr(ptr)->drop_fn = NULL;
  }
  shard_unlock(s);
}

void iris_trait_object_drop(void *ptr) {
  if (!ptr)
    return;
  void *data = *(void **)ptr;
  if (data)
    iris_release_kind(data, IRIS_RC_NATIVE_OBJECT);
}

/* A dropped weak ref must be unlinked from its target before its own block is
 * freed. Otherwise the target keeps a list of dead nodes and later walks into
 * freed memory when it is collected. */
static void unlink_weak_ref_from_target(IrisWeakRef *w) {
  void *target = weak_target_load(w);
  if ((uintptr_t)target <= (uintptr_t)0xFFFF)
    return;
#if !defined(__wasm__)
  if (slab_any()) {
    IrisAllocHeader *shdr = slab_lookup_hdr(target);
    if (shdr) {
      object_lock(target);
      /* The target may have gone meanwhile, and its place be in use again. */
      if (weak_target_load(w) == target) {
        IrisWeakRef **pp = &shdr->weak_refs;
        while (*pp && *pp != w)
          pp = &(*pp)->next_weak;
        if (*pp == w)
          IRIS_SET_PTR(pp, w->next_weak);
      }
      object_unlock(target);
      return;
    }
  }
#endif
  ensure_alloc_shards();
  IrisAllocShard *s = &alloc_shards[alloc_shard_idx(target)];
  shard_lock(s);
  if (shard_contains_locked(s, target)) {
    IrisAllocHeader *hdr = iris_hdr(target);
    IrisWeakRef **pp = &hdr->weak_refs;
    while (*pp && *pp != w)
      pp = &(*pp)->next_weak;
    if (*pp == w)
      *pp = w->next_weak;
  }
  shard_unlock(s);
}

static void rc_free_list_payload(IrisList *list) {
  if (!list)
    return;
  if (list->elem_kind != 0) {
    list_free_numbers(list);
    xfree(list);
    return;
  }
  /* Elements first, while the arena is still there: a list can hold values
   * in its arena and retained objects (strings, records) side by side. Arena
   * values carry IRIS_VFLAG_ARENA, so only owned objects are released. */
  for (size_t i = 0; i < list->len; i++) {
    IrisVal *v = list->data[i];
    if (v && !iris_is_immediate_tag(v) && !(v->vflags & IRIS_VFLAG_ARENA))
      iris_release(v);
  }
  IrisValChunk *c = list->chunks;
  while (c) {
    IrisValChunk *next = c->next;
    xfree(c);
    c = next;
  }
  xfree(list->data);
  list_free_numbers(list);
  xfree(list);
}

static void rc_free_map_payload(IrisMap *m) {
  if (!m)
    return;
  for (size_t i = 0; i < m->n_buckets; i++) {
    IrisMapEntry *e = m->buckets[i];
    while (e) {
      IrisMapEntry *next = e->next;
      if (e->key && e->key != (char *)(e + 1))
        xfree(e->key);
      if (e->val)
        iris_release(e->val);
      if (e->key_val)
        iris_release(e->key_val);
      xfree(e);
      e = next;
    }
  }
  xfree(m->buckets);
  xfree(m->flat);
  while (m->was_flat) {
    IrisFlatMap *t = m->was_flat;
    m->was_flat = t->older;
    xfree(t);
  }
  xfree(m);
}

static void rc_free_channel_payload(IrisChannel *c) {
  if (!c)
    return;
  for (size_t i = 0; i < c->count; i++) {
    size_t idx = (c->head + i) % c->cap;
    if (c->buf[idx])
      iris_release(c->buf[idx]);
  }
  xfree(c->buf);
  pthread_mutex_destroy(&c->mu);
  pthread_cond_destroy(&c->not_empty);
  pthread_cond_destroy(&c->not_full);
  xfree(c);
}

static void rc_free_atomic_payload(IrisAtomic *a) {
  if (!a)
    return;
  if (a->val)
    iris_release(a->val);
  pthread_mutex_destroy(&a->mu);
  xfree(a);
}

static void rc_free_mutex_payload(IrisMutex *m) {
  if (!m)
    return;
  if (m->val)
    iris_release(m->val);
  pthread_mutex_destroy(&m->mu);
  xfree(m);
}

static void rc_free_task_group_payload(IrisTaskGroup *tg) {
  if (!tg)
    return;
  iris_task_group_cancel(tg);
  iris_task_group_join(tg);
  pthread_cond_destroy(&tg->done);
  pthread_mutex_destroy(&tg->mu);
  xfree(tg);
}

static void rc_free_sparse_payload(IrisSparse *sp) {
  if (!sp)
    return;
  for (size_t i = 0; i < sp->len; i++) {
    if (sp->values[i])
      iris_release(sp->values[i]);
  }
  xfree(sp->indices);
  xfree(sp->values);
  xfree(sp);
}

typedef struct IrisTask IrisTask;
static void iris_task_ref(IrisTask *t);
void iris_async_release(void *task);

static void rc_deep_free_by_kind(void *ptr, int32_t kind) {
  if (iris_is_immediate_tag(ptr))
    return;
  switch (kind) {
  case IRIS_RC_BOXED: {
    IrisVal *val = (IrisVal *)ptr;
    if (!ds_contains(val))
      break;
    switch (val->tag) {
    case IRIS_TAG_STR:
      if (val->str)
        iris_release_kind(val->str, IRIS_RC_STR);
      break;
    case IRIS_TAG_LIST:
      iris_release_kind(val->ptr, IRIS_RC_LIST);
      break;
    case IRIS_TAG_MAP:
      iris_release_kind(val->ptr, IRIS_RC_MAP);
      break;
    case IRIS_TAG_OPTION:
      iris_release_kind(val->ptr, IRIS_RC_OPTION);
      break;
    case IRIS_TAG_RESULT:
      iris_release_kind(val->ptr, IRIS_RC_RESULT);
      break;
    case IRIS_TAG_CHAN:
      iris_release_kind(val->ptr, IRIS_RC_CHAN);
      break;
    case IRIS_TAG_ATOMIC:
      iris_release_kind(val->ptr, IRIS_RC_ATOMIC);
      break;
    case IRIS_TAG_GRAD:
      iris_release_kind(val->ptr, IRIS_RC_GRAD);
      break;
    case IRIS_TAG_SPARSE:
      iris_release_kind(val->ptr, IRIS_RC_SPARSE);
      break;
    case IRIS_TAG_MUTEX:
      iris_release_kind(val->ptr, IRIS_RC_MUTEX);
      break;
    case IRIS_TAG_TASK_GROUP:
      iris_release_kind(val->ptr, IRIS_RC_TASK_GROUP);
      break;
    case IRIS_TAG_WEAK_REF:
      iris_release_kind(val->ptr, IRIS_RC_WEAK_REF);
      break;
    case IRIS_TAG_NATIVE_OBJECT:
      iris_release_kind(val->ptr, IRIS_RC_NATIVE_OBJECT);
      break;
    case IRIS_TAG_TENSOR:
      iris_release_kind(val->ptr, IRIS_RC_TENSOR);
      break;
    case IRIS_TAG_TASK:
      iris_release_kind(val->ptr, IRIS_RC_TASK);
      break;
    case IRIS_TAG_TUPLE:
    case IRIS_TAG_STRUCT:
      rc_free_list_payload((IrisList *)val->ptr);
      break;
    case IRIS_TAG_CLOSURE: {
      IrisClosure *c = (IrisClosure *)val->ptr;
      if (c) {
        rc_free_list_payload(c->captures);
        xfree(c);
      }
      break;
    }
    case IRIS_TAG_ENUM: {
      IrisEnum *e = (IrisEnum *)val->ptr;
      if (e) {
        for (size_t i = 0; i < e->len; i++) {
          if (e->fields[i])
            iris_release(e->fields[i]);
        }
        if (!(val->vflags & IRIS_VFLAG_INLINE_ENUM)) {
          xfree(e->fields);
          xfree(e);
        }
      }
      break;
    }
    case IRIS_TAG_TRAIT_OBJECT: {
      void **p = (void **)val->ptr;
      if (p) {
        if (p[0])
          iris_release_kind(p[0], IRIS_RC_NATIVE_OBJECT);
        xfree(p);
      }
      break;
    }
    default:
      break;
    }
    xfree(val);
    break;
  }
  case IRIS_RC_STR:
    if (ds_contains(ptr)) {
      xfree((char *)ptr);
    }
    break;
  case IRIS_RC_LIST:
    rc_free_list_payload((IrisList *)ptr);
    break;
  case IRIS_RC_MAP:
    rc_free_map_payload((IrisMap *)ptr);
    break;
  case IRIS_RC_OPTION: {
    IrisOption *opt = (IrisOption *)ptr;
    if (opt) {
      if (opt->has_value && opt->value)
        iris_release(opt->value);
      xfree(opt);
    }
    break;
  }
  case IRIS_RC_RESULT: {
    IrisResult *res = (IrisResult *)ptr;
    if (res) {
      if (res->value)
        iris_release(res->value);
      xfree(res);
    }
    break;
  }
  case IRIS_RC_CHAN:
    rc_free_channel_payload((IrisChannel *)ptr);
    break;
  case IRIS_RC_ATOMIC:
    rc_free_atomic_payload((IrisAtomic *)ptr);
    break;
  case IRIS_RC_MUTEX:
    rc_free_mutex_payload((IrisMutex *)ptr);
    break;
  case IRIS_RC_GRAD:
    xfree((IrisGrad *)ptr);
    break;
  case IRIS_RC_SPARSE:
    rc_free_sparse_payload((IrisSparse *)ptr);
    break;
  case IRIS_RC_TASK_GROUP:
    rc_free_task_group_payload((IrisTaskGroup *)ptr);
    break;
  case IRIS_RC_NATIVE_OBJECT: {
    /* Nominal records and trait objects store an inline drop_fn in their
     * header; invoke it before freeing the block. */
    IrisNativeDropFn drop = NULL;
    int slab_handled = 0;
#if !defined(__wasm__)
    if (slab_any()) {
      IrisAllocHeader *shdr = slab_lookup_hdr(ptr);
      if (shdr) {
        drop = shdr->drop_fn;
        shdr->drop_fn = NULL;
        slab_handled = 1;
      }
    }
#endif
    if (!slab_handled) {
      ensure_alloc_shards();
      IrisAllocShard *s = &alloc_shards[alloc_shard_idx(ptr)];
      shard_lock(s);
      if (shard_contains_locked(s, ptr)) {
        IrisAllocHeader *hdr = iris_hdr(ptr);
        drop = hdr->drop_fn;
        hdr->drop_fn = NULL;
      }
      shard_unlock(s);
    }
    if (drop)
      drop(ptr);
    xfree(ptr);
    break;
  }
  case IRIS_RC_WEAK_REF:
    unlink_weak_ref_from_target((IrisWeakRef *)ptr);
    if (((IrisWeakRef *)ptr)->snapshot)
      iris_release(((IrisWeakRef *)ptr)->snapshot);
    xfree(ptr);
    break;
  case IRIS_RC_TENSOR:
    iris_tensor_free((IrisTensor *)ptr);
    break;
  case IRIS_RC_TASK:
    iris_async_release(ptr);
    break;
  default:
    xfree(ptr);
    break;
  }
}

static inline int rc_can_form_cycle(const void *ptr, int32_t kind) {
  switch (kind) {
  case IRIS_RC_STR:
  case IRIS_RC_OPTION:
  case IRIS_RC_RESULT:
  case IRIS_RC_WEAK_REF:
  case IRIS_RC_TENSOR:
  case IRIS_RC_GRAD:
  case IRIS_RC_SPARSE:
    return 0;
  case IRIS_RC_BOXED: {
    const IrisVal *v = (const IrisVal *)ptr;
    switch (v->tag) {
    case IRIS_TAG_I64:
    case IRIS_TAG_U64:
    case IRIS_TAG_I32:
    case IRIS_TAG_F64:
    case IRIS_TAG_F32:
    case IRIS_TAG_BOOL:
    case IRIS_TAG_STR:
    case IRIS_TAG_UNIT:
    case IRIS_TAG_ENUM:
    case IRIS_TAG_OPTION:
    case IRIS_TAG_RESULT:
    case IRIS_TAG_TUPLE:
    case IRIS_TAG_GRAD:
    case IRIS_TAG_SPARSE:
    case IRIS_TAG_TENSOR:
    case IRIS_TAG_WEAK_REF:
      return 0;
    default:
      return 1;
    }
  }
  default:
    return 1;
  }
}

void iris_retain_kind(void *ptr, int32_t kind) {
  if (iris_is_immediate_tag(ptr))
    return;
  if (kind == IRIS_RC_TASK) {
    iris_task_ref((IrisTask *)ptr);
    return;
  }
  IrisUiPool *ap = iris_active_ui_pool;
  IrisAllocHeader *hdr = NULL;
#if !defined(__wasm__)
  if (slab_any()) {
    hdr = slab_lookup_hdr(ptr);
    if (hdr) {
      if (HDR_READ(hdr->immortal))
        return;
      if (rc_add(hdr, 1) == 0) {
        HDR_SET(hdr->kind, (int16_t)kind);
        HDR_SET(hdr->color, RC_COLOR_BLACK);
        HDR_SET(hdr->tracked_rc, 1);
        gc_count_new();
      } else {
        if (HDR_READ(hdr->color) != RC_COLOR_BLACK)
          HDR_SET(hdr->color, RC_COLOR_BLACK);
        if (kind != IRIS_RC_BOXED && HDR_READ(hdr->kind) == IRIS_RC_BOXED)
          HDR_SET(hdr->kind, (int16_t)kind);
      }
      if (ap && !iris_ui_pool_owns(ap, ptr)) {
        iris_ui_pool_ext_add(ap, ptr, kind, 1);
      }
      return;
    }
  }
#endif
  ensure_alloc_shards();
  IrisAllocShard *s = &alloc_shards[alloc_shard_idx(ptr)];
  shard_lock(s);
  if (!shard_contains_locked(s, ptr)) {
    shard_unlock(s);
    return;
  }
  hdr = iris_hdr(ptr);
  if (hdr->immortal) {
    shard_unlock(s);
    return;
  }
  int was_tracked = hdr->tracked_rc;
  if (!was_tracked) {
    hdr->tracked_rc = 1;
    hdr->kind = (int16_t)kind;
    hdr->rc = 1;
    hdr->color = RC_COLOR_BLACK;
  } else {
    hdr->rc++;
    hdr->color = RC_COLOR_BLACK;
    if (hdr->kind == IRIS_RC_BOXED && kind != IRIS_RC_BOXED)
      hdr->kind = (int16_t)kind;
  }
  shard_unlock(s);
  if (!was_tracked)
    gc_count_new();
  if (ap && !iris_ui_pool_owns(ap, ptr)) {
    iris_ui_pool_ext_add(ap, ptr, kind, 1);
  }
}

void iris_retain(void *ptr) { iris_retain_kind(ptr, IRIS_RC_BOXED); }

static void rc_free_parts(void *ptr, int32_t kind, IrisAllocHeader *shdr) {
#if !defined(__wasm__)
  IrisVal *val = (IrisVal *)ptr;
  if (shdr && kind == IRIS_RC_BOXED && val->tag == IRIS_TAG_ENUM &&
      (val->vflags & IRIS_VFLAG_INLINE_ENUM) && !iris_ui_pool_any &&
      !IRIS_READ_PTR(&shdr->weak_refs)) {
    /* A choice with its payload in one block, as in a tree: what the line
     * below does too, without finding the block again and again. */
    IrisEnum *e = (IrisEnum *)val->ptr;
    for (size_t i = 0; i < e->len; i++)
      if (e->fields[i])
        iris_release(e->fields[i]);
    size_t bytes = shdr->bytes;
    if (slab_free_block(shdr))
      mem_count(-1, -(int64_t)bytes);
    return;
  }
#endif
  rc_deep_free_by_kind(ptr, kind);
}

/* Frees an object without any reference left. Its parts lose one, and are freed
 * in turn: a chain of a million would need as many calls inside each other. So
 * those far down wait until the calls above them are done. */
#define RC_FREE_DEPTH 100
static void rc_free_object(void *ptr, int32_t kind, IrisAllocHeader *shdr) {
  if (rc_freeing.depth >= RC_FREE_DEPTH) {
    if (rc_freeing.waiting == rc_freeing.room) {
      size_t room = rc_freeing.room ? rc_freeing.room * 2 : 64;
      IrisLateFree *more = (IrisLateFree *)realloc(
          rc_freeing.late, room * sizeof *rc_freeing.late);
      if (more) {
        rc_freeing.late = more;
        rc_freeing.room = room;
      }
    }
    if (rc_freeing.waiting < rc_freeing.room) {
      IrisLateFree *l = &rc_freeing.late[rc_freeing.waiting++];
      l->ptr = ptr;
      l->shdr = shdr;
      l->kind = kind;
      return;
    }
  }
  rc_freeing.depth++;
  rc_free_parts(ptr, kind, shdr);
  gc_count_gone();
  while (rc_freeing.depth == 1 && rc_freeing.waiting > 0) {
    IrisLateFree l = rc_freeing.late[--rc_freeing.waiting];
    rc_free_parts(l.ptr, l.kind, l.shdr);
    gc_count_gone();
  }
  if (--rc_freeing.depth == 0 && rc_freeing.late) {
    free(rc_freeing.late);
    rc_freeing.late = NULL;
    rc_freeing.room = 0;
  }
}

void iris_release_kind(void *ptr, int32_t kind) {
  if (iris_is_immediate_tag(ptr))
    return;
  if (kind == IRIS_RC_TASK) {
    iris_async_release(ptr);
    return;
  }
  IrisUiPool *ap = iris_active_ui_pool;
  int ext_release = (ap && !iris_ui_pool_owns(ap, ptr)) ? 1 : 0;
  int had_entry = 0;
  int should_free = 0;
  int32_t free_kind = kind;

#if !defined(__wasm__)
  if (slab_any()) {
    IrisAllocHeader *shdr = slab_lookup_hdr(ptr);
    if (shdr) {
      if (HDR_READ(shdr->immortal) || !HDR_READ(shdr->tracked_rc))
        return;
      /* What is left to do for an object that stays has to come before the
       * reference is given up: after that, another thread may free it. */
      if (iris_atom_load_i64(&shdr->rc) > 1) {
        int32_t now = HDR_READ(shdr->kind);
        if (kind != IRIS_RC_BOXED && now == IRIS_RC_BOXED) {
          HDR_SET(shdr->kind, (int16_t)kind);
          now = kind;
        }
        if (HDR_READ(shdr->color) != RC_COLOR_GRAY &&
            !HDR_READ(shdr->buffered) && rc_can_form_cycle(ptr, now)) {
          HDR_SET(shdr->color, RC_COLOR_GRAY);
          gc_buffer_root(ptr, shdr);
        }
      }
      if (rc_add(shdr, -1) <= 1) {
        gc_unbuffer_root(ptr, shdr);
        free_kind = HDR_READ(shdr->kind);
        HDR_SET(shdr->color, RC_COLOR_BLACK);
        HDR_SET(shdr->tracked_rc, 0);
        rc_free_object(ptr, free_kind, shdr);
      }
      if (ext_release)
        iris_ui_pool_ext_sub(ap, ptr);
      return;
    }
  }
#endif
  ensure_alloc_shards();
  IrisAllocShard *s = &alloc_shards[alloc_shard_idx(ptr)];
  shard_lock(s);
  if (!shard_contains_locked(s, ptr)) {
    shard_unlock(s);
    return;
  }
  IrisAllocHeader *hdr = iris_hdr(ptr);
  if (hdr->immortal || !hdr->tracked_rc) {
    shard_unlock(s);
    return;
  }
  had_entry = 1;
  hdr->rc--;
  if (hdr->rc <= 0) {
    gc_unbuffer_root(ptr, hdr);
    free_kind = hdr->kind;
    hdr->color = RC_COLOR_BLACK;
    hdr->tracked_rc = 0;
    should_free = 1;
  } else {
    if (kind != IRIS_RC_BOXED && hdr->kind == IRIS_RC_BOXED) {
      hdr->kind = (int16_t)kind;
    }
    if (hdr->color != RC_COLOR_GRAY && !hdr->buffered &&
        rc_can_form_cycle(ptr, hdr->kind)) {
      hdr->color = RC_COLOR_GRAY;
      gc_buffer_root(ptr, hdr);
    }
  }
  shard_unlock(s);

  if (should_free)
    rc_free_object(ptr, free_kind, NULL);
  if (ext_release && had_entry) {
    iris_ui_pool_ext_sub(ap, ptr);
  }
}

void iris_release(void *ptr) { iris_release_kind(ptr, IRIS_RC_BOXED); }

/* Whether a counted object has exactly one reference and no weak one. */
static int rc_is_one(void *ptr) {
  if (iris_is_immediate_tag(ptr))
    return 0;
  int one = 0;
#if !defined(__wasm__)
  if (slab_any()) {
    IrisAllocHeader *shdr = slab_lookup_hdr(ptr);
    if (shdr)
      return HDR_READ(shdr->tracked_rc) && !HDR_READ(shdr->immortal) &&
             iris_atom_load_i64(&shdr->rc) == 1 &&
             !IRIS_READ_PTR(&shdr->weak_refs);
  }
#endif
  ensure_alloc_shards();
  IrisAllocShard *s = &alloc_shards[alloc_shard_idx(ptr)];
  shard_lock(s);
  if (shard_contains_locked(s, ptr)) {
    IrisAllocHeader *hdr = iris_hdr(ptr);
    one = hdr->tracked_rc && !hdr->immortal && hdr->rc == 1 && !hdr->weak_refs;
  }
  shard_unlock(s);
  return one;
}

/* A field can be written into a record in place if the one who writes holds
 * the only reference to it: nobody else can see the change. `shared` is for
 * program state, which other threads may be reading. In a frame pool the
 * record is made anew as before, so the pool knows all of its memory. */
int32_t iris_record_unique(void *record, int32_t shared) {
  if (iris_active_ui_pool || (shared && iris_mt_active()))
    return 0;
  return rc_is_one(record);
}

/* The record at `idx`, if the list has the only reference to it; else NULL.
 * Not in a transaction, which has to be able to put the old record back, and
 * not with threads, which may share the list. */
void *iris_list_unique_record(IrisList *l, int64_t idx) {
  if (!l || l->elem_kind != 0 || idx < 0 || (size_t)idx >= l->len)
    return NULL;
  if (iris_active_ui_pool || iris_tx_top || iris_mt_active())
    return NULL;
  IrisVal *v = l->data[idx];
  if (iris_is_immediate_tag(v) || v->tag != IRIS_TAG_NATIVE_OBJECT ||
      (v->vflags & IRIS_VFLAG_ARENA) || !rc_is_one(v))
    return NULL;
  return rc_is_one(v->ptr) ? v->ptr : NULL;
}

/* Interned string literals. Allocated with an immortal inline header outside
 * any frame pool and excluded from g_raw_bytes_live so steady-state leak
 * checks measure dynamic memory only. */
static pthread_mutex_t iris_intern_mu = PTHREAD_MUTEX_INITIALIZER;

char *iris_intern_lit(char **slot, const char *bytes, int64_t len) {
  if (!slot)
    return (char *)bytes;
  pthread_mutex_lock(&iris_intern_mu);
  char *s = *slot;
  if (!s) {
    size_t n = len > 0 ? (size_t)len : 1;
    char *copy = (char *)xmalloc_raw(n, 0, 0);
    if (bytes && len > 0) {
      memcpy(copy, bytes, n);
    } else {
      copy[0] = '\0';
    }
    copy[n - 1] = '\0';
    IrisAllocHeader *hdr = iris_hdr(copy);
    hdr->bytes = 0;
    hdr->immortal = 1;
    hdr->tracked_rc = 1;
    hdr->rc = 1;
    hdr->kind = IRIS_RC_STR;
    hdr->color = RC_COLOR_BLACK;
    *slot = copy;
    s = copy;
  }
  pthread_mutex_unlock(&iris_intern_mu);
  return s;
}

/* All choices without a payload that have the same number share one box, which
 * nothing changes and nothing frees. */
IrisVal *iris_unit_variant(int64_t tag) {
  static IrisVal *shared[64];
  if (tag < 0 || tag >= 64)
    return iris_box_i64(tag);
  IrisVal *v = IRIS_READ_PTR(&shared[tag]);
  if (v)
    return v;
  pthread_mutex_lock(&iris_intern_mu);
  v = shared[tag];
  if (!v) {
    v = (IrisVal *)xmalloc_raw(sizeof(IrisVal), 0, 0);
    v->tag = IRIS_TAG_I64;
    v->vflags = 0;
    v->i64 = tag;
    IrisAllocHeader *hdr = iris_hdr(v);
    hdr->bytes = 0;
    hdr->rc = 1;
    hdr->kind = IRIS_RC_BOXED;
    hdr->tracked_rc = 1;
    hdr->immortal = 1;
    IRIS_SET_PTR(&shared[tag], v);
  }
  pthread_mutex_unlock(&iris_intern_mu);
  return v;
}

int64_t iris_ui_pool_begin(void) {
  IrisUiPool *p = (IrisUiPool *)calloc(1, sizeof(IrisUiPool));
  if (!p)
    return 0;
  pthread_mutex_init(&p->mu, NULL);
  p->prev_tls = iris_active_ui_pool;
  pthread_mutex_lock(&iris_ui_pool_reg_mu);
  p->next_reg = iris_ui_pool_reg_head;
  iris_ui_pool_reg_head = p;
  iris_ui_pool_any = 1;
  pthread_mutex_unlock(&iris_ui_pool_reg_mu);
  iris_active_ui_pool = p;
  return (int64_t)(uintptr_t)p;
}

int64_t iris_ui_pool_pause(void) {
  IrisUiPool *cur = iris_active_ui_pool;
  iris_active_ui_pool = NULL;
  return (int64_t)(uintptr_t)cur;
}

int64_t iris_ui_pool_resume(int64_t handle) {
  IrisUiPool *prev = iris_active_ui_pool;
  iris_active_ui_pool = (IrisUiPool *)(uintptr_t)handle;
  return (int64_t)(uintptr_t)prev;
}

/* Function-local reference cells can outlive an iteration's frame pool.
 * Its storage is reclaimed in bulk. An old pointer left in the cell could
 * otherwise release a different object at the same address next iteration.
 * Keep detached values and values belonging to an outer pool intact. */
void iris_ui_pool_clear_cell(int64_t handle, void **cell) {
  IrisUiPool *pool = (IrisUiPool *)(uintptr_t)handle;
  if (cell && iris_ui_pool_owns(pool, *cell))
    *cell = NULL;
}

int64_t iris_ui_pool_destroy(int64_t handle) {
  if (handle == 0)
    return 0;
  IrisUiPool *p = (IrisUiPool *)(uintptr_t)handle;
  IrisUiPool *saved_tls = iris_active_ui_pool;
  if (saved_tls == p) {
    saved_tls = p->prev_tls;
  }
  iris_active_ui_pool = NULL;

  /* 1. Release net external retains accumulated while pool was active. */
  if (p->ext_cap > 0 && p->ext) {
    for (size_t i = 0; i < p->ext_cap; i++) {
      void *ep = p->ext[i].ptr;
      int64_t delta = p->ext[i].delta;
      int32_t kind = p->ext[i].kind;
      if (ep && ep != DS_TOMBSTONE && delta > 0) {
        for (int64_t d = 0; d < delta; d++) {
          iris_release_kind(ep, kind);
        }
      }
    }
  }

  /* 2. Unregister pool before clearing shards / freeing. */
  pthread_mutex_lock(&iris_ui_pool_reg_mu);
  IrisUiPool **rpp = &iris_ui_pool_reg_head;
  while (*rpp) {
    if (*rpp == p) {
      *rpp = p->next_reg;
      break;
    }
    rpp = &((*rpp)->next_reg);
  }
  iris_ui_pool_any = (iris_ui_pool_reg_head != NULL) ? 1 : 0;
  pthread_mutex_unlock(&iris_ui_pool_reg_mu);

  /* 3. Remove from alloc_shards, update counters, invalidate weak refs, and
   * free the inline-header blocks directly. */
  if (p->ptr_cap > 0 && p->ptrs) {
    ensure_alloc_shards();
    int64_t freed_count = 0;
    int64_t freed_bytes = 0;
    int64_t rc_freed = 0;
    for (size_t i = 0; i < p->ptr_cap; i++) {
      void *v = p->ptrs[i];
      if (!v || v == DS_TOMBSTONE)
        continue;
      IrisAllocShard *s = &alloc_shards[alloc_shard_idx(v)];
      pthread_mutex_lock(&s->mu);
      int removed = shard_remove_locked(s, v);
      IrisAllocHeader *hdr = removed ? iris_hdr(v) : NULL;
      size_t bytes = hdr ? hdr->bytes : 0;
      int was_rc = (hdr && hdr->tracked_rc && !hdr->immortal) ? 1 : 0;
      if (hdr)
        invalidate_weak_refs_hdr_locked(hdr);
      pthread_mutex_unlock(&s->mu);
      if (removed) {
        freed_count++;
        freed_bytes += (int64_t)bytes;
        if (was_rc)
          rc_freed++;
        free(hdr);
      }
    }
    if (freed_count > 0) {
      iris_atom_add_i64(&g_raw_frees, freed_count);
      iris_atom_add_i64(&g_raw_bytes_live, -freed_bytes);
    }
    if (rc_freed > 0) {
      iris_atom_add_i64(&gc_total_freed, rc_freed);
      iris_atom_add_i64(&gc_rc_live, -rc_freed);
    }
    p->bytes_live = 0;
    free(p->ptrs);
    free(p->ptr_bytes);
  }

  free(p->ext);
  pthread_mutex_destroy(&p->mu);
  free(p);
  iris_active_ui_pool = saved_tls;
  return 0;
}

int64_t iris_async_pause_pool(void) {
  IrisUiPool *p = iris_active_ui_pool;
  iris_active_ui_pool = NULL;
  return (int64_t)(uintptr_t)p;
}

void iris_async_resume_pool(int64_t handle) {
  iris_active_ui_pool = (IrisUiPool *)(uintptr_t)handle;
}

/* Drop an owned temporary IrisVal box. */
void iris_drop_box(IrisVal *value) {
  if (iris_is_immediate_tag(value))
    return;
  int found = 0;
  int tracked = 0;
#if !defined(__wasm__)
  if (slab_any()) {
    IrisAllocHeader *shdr = slab_lookup_hdr(value);
    if (shdr) {
      found = 1;
      tracked = HDR_READ(shdr->tracked_rc);
    }
  }
#endif
  if (!found) {
    ensure_alloc_shards();
    IrisAllocShard *s = &alloc_shards[alloc_shard_idx(value)];
    shard_lock(s);
    found = shard_contains_locked(s, value);
    tracked = found ? iris_hdr(value)->tracked_rc : 0;
    shard_unlock(s);
  }
  if (!found)
    return;
  if (tracked)
    iris_release(value);
  else
    rc_deep_free_by_kind(value, IRIS_RC_BOXED);
}

/* Unbox a heap payload from a temporary IrisVal* returned by ListPop/ChanRecv,
 * transferring +1 ownership of the inner object and freeing the wrapper box. */
void *iris_unbox_pop_ptr(IrisVal *box, int32_t kind) {
  if (!box)
    return NULL;
  if (iris_is_immediate_tag(box))
    return (void *)box;
  if (box->tag == IRIS_TAG_TUPLE || box->tag == IRIS_TAG_CLOSURE ||
      box->tag == IRIS_TAG_ENUM || box->tag == IRIS_TAG_STRUCT) {
    int tracked = 0;
    int slab_hit = 0;
#if !defined(__wasm__)
    if (slab_any()) {
      IrisAllocHeader *shdr = slab_lookup_hdr(box);
      if (shdr) {
        slab_hit = 1;
        tracked = HDR_READ(shdr->tracked_rc);
      }
    }
#endif
    if (!slab_hit) {
      ensure_alloc_shards();
      IrisAllocShard *s = &alloc_shards[alloc_shard_idx(box)];
      shard_lock(s);
      tracked = shard_contains_locked(s, box) ? iris_hdr(box)->tracked_rc : 0;
      shard_unlock(s);
    }
    if (!tracked)
      iris_retain_kind(box, IRIS_RC_BOXED);
    return (void *)box;
  }
  void *inner = (box->tag == IRIS_TAG_STR) ? (void *)box->str : box->ptr;
  if (inner)
    iris_retain_kind(inner, kind);
  iris_drop_box(box);
  return inner;
}

int64_t iris_refcount(void *ptr) {
  if (!ptr || (uintptr_t)ptr <= (uintptr_t)0xFFFF)
    return 0;
#if !defined(__wasm__)
  if (slab_any()) {
    IrisAllocHeader *shdr = slab_lookup_hdr(ptr);
    if (shdr)
      return HDR_READ(shdr->tracked_rc) ? iris_atom_load_i64(&shdr->rc) : 0;
  }
#endif
  ensure_alloc_shards();
  IrisAllocShard *s = &alloc_shards[alloc_shard_idx(ptr)];
  shard_lock(s);
  int64_t c = 0;
  if (shard_contains_locked(s, ptr)) {
    IrisAllocHeader *hdr = iris_hdr(ptr);
    c = hdr->tracked_rc ? hdr->rc : 0;
  }
  shard_unlock(s);
  return c;
}

/* ── Bacon-Rajan cycle collector ─────────────────────────────────────────── */

typedef void (*ChildFn)(void *, void *);
static void rc_each_child(void *ptr, int32_t kind, ChildFn fn, void *ctx) {
  if (iris_is_immediate_tag(ptr))
    return;
  switch (kind) {
  case IRIS_RC_BOXED: {
    IrisVal *val = (IrisVal *)ptr;
    switch (val->tag) {
    case IRIS_TAG_LIST:
    case IRIS_TAG_MAP:
    case IRIS_TAG_OPTION:
    case IRIS_TAG_RESULT:
    case IRIS_TAG_CHAN:
    case IRIS_TAG_ATOMIC:
    case IRIS_TAG_GRAD:
    case IRIS_TAG_SPARSE:
    case IRIS_TAG_MUTEX:
    case IRIS_TAG_TASK_GROUP:
    case IRIS_TAG_NATIVE_OBJECT:
    case IRIS_TAG_TENSOR:
      if (val->ptr)
        fn(val->ptr, ctx);
      break;
    case IRIS_TAG_TUPLE:
    case IRIS_TAG_STRUCT: {
      IrisList *list = (IrisList *)val->ptr;
      if (list && list->elem_kind == 0)
        for (size_t i = 0; i < list->len; i++)
          fn(list->data[i], ctx);
      break;
    }
    case IRIS_TAG_CLOSURE: {
      IrisClosure *c = (IrisClosure *)val->ptr;
      if (c && c->captures && c->captures->elem_kind == 0) {
        for (size_t i = 0; i < c->captures->len; i++)
          fn(c->captures->data[i], ctx);
      }
      break;
    }
    case IRIS_TAG_ENUM: {
      IrisEnum *e = (IrisEnum *)val->ptr;
      if (e) {
        for (size_t i = 0; i < e->len; i++)
          fn(e->fields[i], ctx);
      }
      break;
    }
    case IRIS_TAG_TRAIT_OBJECT: {
      void **p = (void **)val->ptr;
      if (p && p[0])
        fn(p[0], ctx);
      break;
    }
    default:
      break;
    }
    break;
  }
  case IRIS_RC_LIST: {
    IrisList *list = (IrisList *)ptr;
    if (list && list->elem_kind == 0)
      for (size_t i = 0; i < list->len; i++)
        fn(list->data[i], ctx);
    break;
  }
  case IRIS_RC_MAP: {
    IrisMap *m = (IrisMap *)ptr;
    if (m)
      for (size_t i = 0; i < m->n_buckets; i++)
        for (IrisMapEntry *e = m->buckets[i]; e; e = e->next) {
          if (!e->is_inline_i64 && e->val)
            fn(e->val, ctx);
          if (e->key_val)
            fn(e->key_val, ctx);
        }
    break;
  }
  case IRIS_RC_OPTION: {
    IrisOption *opt = (IrisOption *)ptr;
    if (opt && opt->has_value)
      fn(opt->value, ctx);
    break;
  }
  case IRIS_RC_RESULT: {
    IrisResult *res = (IrisResult *)ptr;
    if (res && res->value)
      fn(res->value, ctx);
    break;
  }
  case IRIS_RC_CHAN: {
    IrisChannel *c = (IrisChannel *)ptr;
    if (c) {
      for (size_t i = 0; i < c->count; i++) {
        size_t idx = (c->head + i) % c->cap;
        fn(c->buf[idx], ctx);
      }
    }
    break;
  }
  case IRIS_RC_ATOMIC: {
    IrisAtomic *a = (IrisAtomic *)ptr;
    if (a && a->val)
      fn(a->val, ctx);
    break;
  }
  case IRIS_RC_MUTEX: {
    IrisMutex *m = (IrisMutex *)ptr;
    if (m && m->val)
      fn(m->val, ctx);
    break;
  }
  case IRIS_RC_SPARSE: {
    IrisSparse *sp = (IrisSparse *)ptr;
    if (sp)
      for (size_t i = 0; i < sp->len; i++)
        fn(sp->values[i], ctx);
    break;
  }
  default:
    break;
  }
}

static IrisAllocHeader *gc_lookup_tracked_hdr(void *ptr) {
  if (!ptr || (uintptr_t)ptr <= (uintptr_t)0xFFFF)
    return NULL;
#if !defined(__wasm__)
  if (slab_any()) {
    IrisAllocHeader *shdr = slab_lookup_hdr(ptr);
    if (shdr)
      return HDR_READ(shdr->tracked_rc) && !HDR_READ(shdr->immortal) ? shdr
                                                                     : NULL;
  }
#endif
  IrisAllocShard *s = &alloc_shards[alloc_shard_idx(ptr)];
  shard_lock(s);
  IrisAllocHeader *hdr = shard_contains_locked(s, ptr) ? iris_hdr(ptr) : NULL;
  if (hdr && (!hdr->tracked_rc || hdr->immortal))
    hdr = NULL;
  shard_unlock(s);
  return hdr;
}

static void rc_mark_gray_child(void *child, void *ctx) {
  (void)ctx;
  IrisAllocHeader *hdr = gc_lookup_tracked_hdr(child);
  if (hdr)
    hdr->scan_count--;
}

static void rc_scan_black_child(void *child, void *ctx);
static void rc_scan_black_node(void *ptr, IrisAllocHeader *hdr) {
  if (!hdr || hdr->color == RC_COLOR_BLACK)
    return;
  hdr->color = RC_COLOR_BLACK;
  rc_each_child(ptr, hdr->kind, rc_scan_black_child, NULL);
}
static void rc_scan_black_child(void *child, void *ctx) {
  (void)ctx;
  IrisAllocHeader *hdr = gc_lookup_tracked_hdr(child);
  if (hdr) {
    hdr->scan_count++;
    rc_scan_black_node(child, hdr);
  }
}

static void gc_collect_cycles_locked(void) {
  ensure_alloc_shards();
  pthread_mutex_lock(&gc_roots_mu);
  size_t n = possible_roots.live;
  if (n == 0) {
    pthread_mutex_unlock(&gc_roots_mu);
    return;
  }
  void **roots = (void **)malloc(n * sizeof(void *));
  if (!roots) {
    pthread_mutex_unlock(&gc_roots_mu);
    return;
  }
  size_t next = 0;
  for (size_t i = 0; i < possible_roots.cap; i++) {
    void *root = possible_roots.slots[i];
    if (root && root != DS_TOMBSTONE)
      roots[next++] = root;
    possible_roots.slots[i] = NULL;
  }
  possible_roots.used = possible_roots.live = 0;
  pthread_mutex_unlock(&gc_roots_mu);

  /* Phase 1: Init scan_count from live rc for all gray roots. */
  for (size_t i = 0; i < n; i++) {
    IrisAllocHeader *hdr = gc_lookup_tracked_hdr(roots[i]);
    if (hdr && hdr->color == RC_COLOR_GRAY)
      hdr->scan_count = hdr->rc;
  }

  /* Phase 2: Subtract intra-cycle child references. */
  for (size_t i = 0; i < n; i++) {
    IrisAllocHeader *hdr = gc_lookup_tracked_hdr(roots[i]);
    if (hdr && hdr->color == RC_COLOR_GRAY)
      rc_each_child(roots[i], hdr->kind, rc_mark_gray_child, NULL);
  }

  /* Phase 3: Restore externally-referenced graphs to BLACK, mark WHITE. */
  void **white = (void **)malloc(n * sizeof(void *));
  size_t nwhite = 0;
  for (size_t i = 0; i < n; i++) {
    IrisAllocHeader *hdr = gc_lookup_tracked_hdr(roots[i]);
    if (!hdr)
      continue;
    hdr->buffered = 0;
    if (hdr->color == RC_COLOR_GRAY) {
      if (hdr->scan_count > 0) {
        rc_scan_black_node(roots[i], hdr);
      } else {
        hdr->color = RC_COLOR_WHITE;
        if (white)
          white[nwhite++] = roots[i];
      }
    }
  }
  free(roots);

  /* Mark white nodes immortal first so releasing sibling cycle pointers does
   * not recursively double-free another node already queued in white[]. */
  if (white && nwhite > 0) {
    int32_t *wkinds = (int32_t *)malloc(nwhite * sizeof(int32_t));
    size_t valid_white = 0;
    for (size_t i = 0; i < nwhite; i++) {
      IrisAllocHeader *hdr = gc_lookup_tracked_hdr(white[i]);
      if (hdr && hdr->color == RC_COLOR_WHITE) {
        hdr->immortal = 1;
        hdr->tracked_rc = 0;
        white[valid_white] = white[i];
        if (wkinds)
          wkinds[valid_white] = hdr->kind;
        valid_white++;
      }
    }
    for (size_t i = 0; i < valid_white; i++) {
      int32_t k = wkinds ? wkinds[i] : IRIS_RC_BOXED;
      rc_deep_free_by_kind(white[i], k);
      iris_atom_add_i64(&gc_cycles_collected, 1);
      iris_atom_add_i64(&gc_total_freed, 1);
      iris_atom_add_i64(&gc_rc_live, -1);
    }
    free(wkinds);
  }
  free(white);
}

static void iris_gc_cycle_collect_impl(void) {
  if (!gc_begin_collection())
    return;
  gc_collect_cycles_locked();
  pthread_mutex_unlock(&gc_cycle_mu);
}

#if !defined(__wasm__)
/* The next object of the pool, from `*page` on, that still has a reference
 * count: with `dead`, one whose count is zero; else any, which then is marked
 * so that nothing frees it a second time. */
static void *slab_next_object(size_t *page, int dead, int32_t *kind) {
  void *found = NULL;
  slab_lock();
  for (; *page < g_slab_list_len; (*page)++) {
    IrisSlabPageHdr *ph = g_slab_list[*page];
    char *p = (char *)ph + sizeof(IrisSlabPageHdr);
    char *end = (char *)ph + IRIS_SLAB_PAGE_SIZE;
    for (; !found && p + ph->stride <= end; p += ph->stride) {
      IrisAllocHeader *hdr = (IrisAllocHeader *)p;
      if (HDR_READ(hdr->slab_cls) != (uint8_t)(ph->cls + 1) ||
          !HDR_READ(hdr->tracked_rc) || HDR_READ(hdr->immortal) ||
          (dead && iris_atom_load_i64(&hdr->rc) > 0))
        continue;
      if (!dead)
        HDR_SET(hdr->immortal, 1);
      HDR_SET(hdr->tracked_rc, 0);
      *kind = HDR_READ(hdr->kind);
      found = (void *)(hdr + 1);
    }
    if (found)
      break;
  }
  slab_unlock();
  return found;
}
#endif

void iris_gc_collect(void) {
  if (!gc_begin_collection())
    return;
  gc_collect_cycles_locked();
#if !defined(__wasm__)
  for (int found = 1; found;) {
    size_t page = 0;
    void *victim;
    int32_t vkind;
    for (found = 0; (victim = slab_next_object(&page, 1, &vkind)); found = 1) {
      rc_deep_free_by_kind(victim, vkind);
      gc_count_gone();
    }
  }
#endif
  ensure_alloc_shards();
  /* Also sweep any zero-rc tracked objects left behind (should be rare). */
  for (size_t si = 0; si < ALLOC_SHARDS; si++) {
    for (;;) {
      void *victim = NULL;
      int32_t vkind = IRIS_RC_BOXED;
      IrisAllocShard *s = &alloc_shards[si];
      pthread_mutex_lock(&s->mu);
      for (size_t i = 0; i < s->cap; i++) {
        void *p = s->slots[i];
        if (!p || p == DS_TOMBSTONE)
          continue;
        IrisAllocHeader *hdr = iris_hdr(p);
        if (hdr->tracked_rc && !hdr->immortal && hdr->rc <= 0) {
          hdr->tracked_rc = 0;
          victim = p;
          vkind = hdr->kind;
          break;
        }
      }
      pthread_mutex_unlock(&s->mu);
      if (!victim)
        break;
      if (g_rc_deep_free_hook)
        g_rc_deep_free_hook(victim, vkind);
      iris_atom_add_i64(&gc_total_freed, 1);
      iris_atom_add_i64(&gc_rc_live, -1);
    }
  }
  pthread_mutex_unlock(&gc_cycle_mu);
}

int64_t iris_gc_stats_allocated(void) {
  mem_settle_counts();
  return iris_atom_load_i64(&gc_total_allocated);
}

int64_t iris_gc_stats_freed(void) {
  mem_settle_counts();
  return iris_atom_load_i64(&gc_total_freed);
}

static void iris_runtime_cleanup(void) {
  const char *leak_check = getenv("IRIS_LEAK_CHECK");
  const char *free_at_exit = getenv("IRIS_FREE_AT_EXIT");
  const char *mem_report = getenv("IRIS_MEM_REPORT");
  int want_leak_check = (leak_check && leak_check[0] && leak_check[0] != '0');
  int want_mem_report = (mem_report && mem_report[0] && mem_report[0] != '0');
  int want_free = want_leak_check || want_mem_report ||
                  (free_at_exit && free_at_exit[0] && free_at_exit[0] != '0');
  if (!want_free)
    return;

  if (g_tape_cleanup_hook)
    g_tape_cleanup_hook();
  if (g_gc_collect_hook)
    g_gc_collect_hook();

  iris_tensor_pool_destroy();
  if (want_leak_check) {
    mem_settle_counts();
    int64_t raw_live = iris_atom_load_i64(&g_raw_bytes_live) + node_bytes_live();
    int64_t rc_live = iris_atom_load_i64(&gc_rc_live);
    int64_t tasks_live = iris_atom_load_i64(&g_tasks_live);
    if (raw_live != 0 || rc_live != 0 || tasks_live != 0) {
      fprintf(stderr,
              "iris leak check: raw_bytes_live=%" PRId64 " rc_live=%" PRId64
              " tasks_live=%" PRId64 "\n",
              raw_live, rc_live, tasks_live);
    }
  }

  /* Drain any remaining non-immortal tracked objects safely. */
#if !defined(__wasm__)
  size_t page = 0;
  void *left;
  int32_t left_kind;
  while ((left = slab_next_object(&page, 0, &left_kind))) {
    if (g_rc_deep_free_hook)
      g_rc_deep_free_hook(left, left_kind);
    gc_count_gone();
  }
#endif
  for (size_t si = 0; si < ALLOC_SHARDS; si++) {
    for (;;) {
      void *victim = NULL;
      int32_t vkind = IRIS_RC_BOXED;
      IrisAllocShard *s = &alloc_shards[si];
      shard_lock(s);
      for (size_t i = 0; i < s->cap; i++) {
        void *p = s->slots[i];
        if (!p || p == DS_TOMBSTONE)
          continue;
        IrisAllocHeader *hdr = iris_hdr(p);
        if (hdr->tracked_rc && !hdr->immortal) {
          hdr->immortal = 1;
          hdr->tracked_rc = 0;
          victim = p;
          vkind = hdr->kind;
          break;
        }
      }
      shard_unlock(s);
      if (!victim)
        break;
      if (g_rc_deep_free_hook)
        g_rc_deep_free_hook(victim, vkind);
      iris_atom_add_i64(&gc_total_freed, 1);
      iris_atom_add_i64(&gc_rc_live, -1);
    }
  }
  if (want_mem_report) {
    int64_t total_allocs = iris_atom_load_i64(&g_raw_allocs);
    int64_t total_freed = iris_atom_load_i64(&g_raw_frees);
    int64_t peak_heap = iris_atom_load_i64(&g_raw_bytes_peak);
    mem_settle_counts();
    int64_t retained_bytes =
        iris_atom_load_i64(&g_raw_bytes_live) + node_bytes_live();
    int64_t rc_live = iris_atom_load_i64(&gc_rc_live);
#if !defined(__wasm__)
    size_t slab_pages = g_slab_pages_live;
    size_t slab_bytes = g_slab_pages_live * IRIS_SLAB_PAGE_SIZE;
#else
    size_t slab_pages = 0;
    size_t slab_bytes = 0;
#endif
    fprintf(stderr,
            "IRIS_MEM_REPORT: total_allocs=%" PRId64 " total_freed=%" PRId64
            " peak_heap_bytes=%" PRId64 " retained_bytes=%" PRId64
            " rc_live=%" PRId64
            " slab_pages=%zu slab_bytes=%zu alloc_hdr_bytes=%zu\n",
            total_allocs, total_freed, peak_heap, retained_bytes, rc_live,
            slab_pages, slab_bytes, sizeof(IrisAllocHeader));
  }
  free(possible_roots.slots);
  possible_roots.slots = NULL;
  possible_roots.used = possible_roots.live = possible_roots.cap = 0;
}

#if !defined(__wasm__)
/* With stdout in a pipe, the C library holds what a program prints until it
 * has some kilobytes of it, so an editor showed nothing until the program
 * ended. `iris run` asks for it to be passed on (IRIS_SHOW_OUTPUT=1); output
 * to a file stays buffered, which is faster. */
#ifdef _WIN32
/* Held while the thread flushes, and for good once the program ends: a thread
 * that Windows stops inside fflush keeps stdout locked, and the last output
 * would be lost. */
static SRWLOCK iris_showing_output = SRWLOCK_INIT;

static DWORD WINAPI iris_show_output(LPVOID unused) {
  (void)unused;
  for (;;) {
    Sleep(30);
    AcquireSRWLockExclusive(&iris_showing_output);
    fflush(stdout);
    ReleaseSRWLockExclusive(&iris_showing_output);
  }
}

static void iris_stop_showing_output(void) {
  AcquireSRWLockExclusive(&iris_showing_output);
}
#else
static void *iris_show_output(void *unused) {
  (void)unused;
  /* The program's signals are for its own threads. */
  sigset_t all;
  sigfillset(&all);
  pthread_sigmask(SIG_BLOCK, &all, NULL);
  struct timespec pause = {0, 30 * 1000 * 1000};
  for (;;) {
    nanosleep(&pause, NULL);
    fflush(stdout);
  }
  return NULL;
}
#endif

static void iris_start_showing_output(void) {
  const char *asked = getenv("IRIS_SHOW_OUTPUT");
  if (!asked || strcmp(asked, "1") != 0)
    return;
#ifdef _WIN32
  if (GetFileType(GetStdHandle(STD_OUTPUT_HANDLE)) != FILE_TYPE_PIPE)
    return;
  HANDLE thread =
      CreateThread(NULL, 64 * 1024, iris_show_output, NULL,
                   STACK_SIZE_PARAM_IS_A_RESERVATION, NULL);
  if (thread) {
    CloseHandle(thread);
    atexit(iris_stop_showing_output);
  }
#else
  struct stat out;
  if (fstat(1, &out) != 0 || !(S_ISFIFO(out.st_mode) || S_ISSOCK(out.st_mode)))
    return;
  pthread_t thread;
  if (pthread_create(&thread, NULL, iris_show_output, NULL) == 0)
    pthread_detach(thread);
#endif
}
#else
static void iris_start_showing_output(void) {}
#endif

#if defined(_MSC_VER) && defined(__clang__)
/* Clang targeting MSVC discards the unused static section entry below.
 * Register cleanup directly without installing extra exception handlers. */
__attribute__((constructor)) static void iris_runtime_init(void) {
  iris_start_showing_output();
  atexit(iris_runtime_cleanup);
}
#elif defined(_MSC_VER)
/* MSVC uses section-based initialization. */
static int _iris_runtime_init(void) {
  iris_start_showing_output();
  atexit(iris_runtime_cleanup);
  return 0;
}
#pragma section(".CRT$XCU", read)
__declspec(allocate(".CRT$XCU")) static int (*_iris_init_ptr)(void) =
    _iris_runtime_init;
#else
#ifdef _WIN32
/* A stack overflow ends the process with 0xC00000FD and no word of why.
 * Report it the way the interpreter does. Very little stack is left in the
 * handler, so only Win32 calls: no stdio. */
static LONG WINAPI iris_stack_overflow_handler(EXCEPTION_POINTERS *info) {
  if (info && info->ExceptionRecord &&
      info->ExceptionRecord->ExceptionCode == EXCEPTION_STACK_OVERFLOW) {
    char buf[512];
    /* Keep what the program printed. The CRT's stream locks are
     * recursive, so this cannot deadlock on this thread; the stack
     * guarantee set at start-up leaves room for it. */
    fflush(stdout);
    iris_emit_report(
        buf,
        iris_format_report(
            buf, sizeof buf, "E0408",
            "stack overflow: the recursion is too deep, or never ends", 1));
    TerminateProcess(GetCurrentProcess(), 101);
  }
  return EXCEPTION_CONTINUE_SEARCH;
}
#elif !defined(__wasm__)
/* The main thread's stack: a fault inside it, below its top, is an
 * overflow; anywhere else it is a bad memory access. */
static uintptr_t iris_stack_top = 0;
static uintptr_t iris_stack_span = 0;

static void iris_segv_handler(int sig, siginfo_t *info, void *ctx) {
  (void)sig;
  (void)ctx;
  uintptr_t addr = info ? (uintptr_t)info->si_addr : 0;
  int overflow = iris_stack_top && addr < iris_stack_top &&
                 iris_stack_top - addr <= iris_stack_span;
  char buf[512];
  fflush(stdout);
  iris_emit_report(
      buf,
      overflow
          ? iris_format_report(
                buf, sizeof buf, "E0408",
                "stack overflow: the recursion is too deep, or never ends", 1)
          : iris_format_report(buf, sizeof buf, "E0400",
                               "invalid memory access (segmentation fault): a "
                               "bug in IRIS or in a C library it calls",
                               1));
  _exit(101);
}
#endif

__attribute__((constructor)) static void iris_runtime_init(void) {
  iris_start_showing_output();
#ifdef _WIN32
  {
    /* Room for the handler to run once the stack is gone. */
    ULONG guarantee = 64 * 1024;
    SetThreadStackGuarantee(&guarantee);
    MEMORY_BASIC_INFORMATION mbi;
    if (VirtualQuery(&mbi, &mbi, sizeof(mbi))) {
      uintptr_t base = (uintptr_t)mbi.AllocationBase;
      uintptr_t here = (uintptr_t)&mbi;
      uintptr_t margin = 128u * 1024u;
      iris_stack_warn_limit =
          (here > base + margin) ? (int64_t)(base + margin) : (int64_t)base;
    }
  }
  AddVectoredExceptionHandler(1, iris_stack_overflow_handler);
#elif !defined(__wasm__)
  {
    int here = 0;
    struct rlimit rl;
    iris_stack_top = (uintptr_t)&here;
    iris_stack_span =
        (getrlimit(RLIMIT_STACK, &rl) == 0 && rl.rlim_cur != RLIM_INFINITY)
            ? (uintptr_t)rl.rlim_cur + 1024 * 1024
            : (uintptr_t)64 * 1024 * 1024;
    if (getrlimit(RLIMIT_STACK, &rl) == 0 && rl.rlim_cur != RLIM_INFINITY &&
        rl.rlim_cur > 256u * 1024u && iris_stack_top > (uintptr_t)rl.rlim_cur) {
      iris_stack_warn_limit =
          (int64_t)(iris_stack_top - (uintptr_t)rl.rlim_cur + 128u * 1024u);
    }
  }
  /* An alternate stack, so the handler can run when the stack is gone. */
  static char altstack[64 * 1024];
  stack_t ss;
  ss.ss_sp = altstack;
  ss.ss_size = sizeof altstack;
  ss.ss_flags = 0;
  if (sigaltstack(&ss, NULL) == 0) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = iris_segv_handler;
    sa.sa_flags = SA_ONSTACK | SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGSEGV, &sa, NULL);
  }
#endif
#if !defined(__wasm__)
  iris_error_file = getenv("IRIS_ERROR_FILE");
  if (iris_error_file && !*iris_error_file)
    iris_error_file = NULL;
#endif
  atexit(iris_runtime_cleanup);
}
#endif

/* ====================================================================
 * Sandbox / Security Policy (C runtime side)
 * ====================================================================
 * Simple global flags. The Rust-side SecurityPolicy is the authoritative
 * source; this C-side mirror is for native-compiled IRIS programs.
 */

/* ---- Full SecurityPolicy mediation for native binaries & JIT runtime ---- */
typedef struct {
  char **items;
  size_t count;
  size_t cap;
} IrisSandboxList;

typedef struct {
  void *handle;
  char *path;
  int is_write;
} IrisSandboxOpenFile;

typedef struct {
  int initialized;
  int locked;
  int allow_fs_read;
  int allow_fs_write;
  int allow_network;
  int allow_ffi;
  int allow_process;
  int64_t max_file_write_bytes;
  int64_t max_open_files;
  int64_t max_connections;
  int64_t open_files;
  int64_t open_connections;
  IrisSandboxList fs_read_allow;
  IrisSandboxList fs_write_allow;
  IrisSandboxList fs_block;
  IrisSandboxList net_allow;
  IrisSandboxList net_block;
  IrisSandboxList ffi_allow;
  IrisSandboxOpenFile *tracked_files;
  size_t tracked_files_count;
  size_t tracked_files_cap;
  int64_t *tracked_conns;
  size_t tracked_conns_count;
  size_t tracked_conns_cap;
} IrisSandboxState;

static pthread_mutex_t iris_sandbox_mu = PTHREAD_MUTEX_INITIALIZER;
static IrisSandboxState iris_sb = {0,
                                   0,
                                   1,
                                   1,
                                   1,
                                   1,
                                   1,
                                   0,
                                   0,
                                   0,
                                   0,
                                   0,
                                   {NULL, 0, 0},
                                   {NULL, 0, 0},
                                   {NULL, 0, 0},
                                   {NULL, 0, 0},
                                   {NULL, 0, 0},
                                   {NULL, 0, 0},
                                   NULL,
                                   0,
                                   0,
                                   NULL,
                                   0,
                                   0};

static char *sb_strdup_raw(const char *s) {
  if (!s)
    return NULL;
  size_t len = strlen(s);
  char *out = (char *)malloc(len + 1);
  if (!out)
    return NULL;
  memcpy(out, s, len + 1);
  return out;
}

static void sb_list_clear(IrisSandboxList *list) {
  for (size_t i = 0; i < list->count; i++) {
    free(list->items[i]);
  }
  free(list->items);
  list->items = NULL;
  list->count = 0;
  list->cap = 0;
}

static void sb_list_push(IrisSandboxList *list, const char *s) {
  if (!s || !*s)
    return;
  if (list->count == list->cap) {
    size_t next = list->cap ? list->cap * 2 : 8;
    char **grown = (char **)realloc(list->items, next * sizeof(char *));
    if (!grown)
      return;
    list->items = grown;
    list->cap = next;
  }
  char *copy = sb_strdup_raw(s);
  if (copy)
    list->items[list->count++] = copy;
}

static int sb_ascii_tolower(int c) {
  return (c >= 'A' && c <= 'Z') ? (c + ('a' - 'A')) : c;
}

static int sb_strcasecmp(const char *a, const char *b) {
  if (!a || !b)
    return a == b ? 0 : 1;
  while (*a && *b) {
    int ca = sb_ascii_tolower((unsigned char)*a++);
    int cb = sb_ascii_tolower((unsigned char)*b++);
    if (ca != cb)
      return ca - cb;
  }
  return sb_ascii_tolower((unsigned char)*a) -
         sb_ascii_tolower((unsigned char)*b);
}

static int sb_normalize_path(const char *in, char *out, size_t cap) {
  if (!in || cap == 0)
    return -1;
  size_t o = 0;
  for (size_t i = 0; in[i] != '\0'; i++) {
    char c = (in[i] == '\\') ? '/' : in[i];
    /* Collapse duplicate slashes except leading UNC // */
    if (c == '/' && o > 0 && out[o - 1] == '/' && !(o == 1 && out[0] == '/'))
      continue;
    if (o + 1 >= cap)
      return -1;
    out[o++] = c;
  }
  while (o > 1 && out[o - 1] == '/') {
    if (o == 3 && out[1] == ':' && out[2] == '/')
      break;
    o--;
  }
  out[o] = '\0';
  return 0;
}

static int sb_path_is_safe(const char *raw) {
  if (!raw || !*raw)
    return 0;
  /* Reject Windows device namespace prefixes even with normalized slashes. */
  if ((raw[0] == '\\' || raw[0] == '/') && (raw[1] == '\\' || raw[1] == '/') &&
      (raw[2] == '.' || raw[2] == '?') && (raw[3] == '\\' || raw[3] == '/')) {
#ifdef _WIN32
    return 0;
#endif
  }
  const char *seg_start = raw;
  for (const char *p = raw;; p++) {
    if (*p == '/' || *p == '\\' || *p == '\0') {
      size_t len = (size_t)(p - seg_start);
      if (len == 2 && seg_start[0] == '.' && seg_start[1] == '.')
        return 0;
      if (*p == '\0')
        break;
      seg_start = p + 1;
    }
  }
#ifdef _WIN32
  /* Check final component stem against DOS reserved device names. */
  const char *last_sep = NULL;
  for (const char *p = raw; *p; p++) {
    if (*p == '/' || *p == '\\')
      last_sep = p;
  }
  const char *base = last_sep ? last_sep + 1 : raw;
  const char *dot = strchr(base, '.');
  size_t stem_len = dot ? (size_t)(dot - base) : strlen(base);
  static const char *const dev_names[] = {
      "CON",  "PRN",  "AUX",  "NUL",  "COM1", "COM2", "COM3", "COM4",
      "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3",
      "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9"};
  if (stem_len >= 3 && stem_len <= 4) {
    char upper[8];
    for (size_t i = 0; i < stem_len; i++) {
      char c = base[i];
      upper[i] = (c >= 'a' && c <= 'z') ? (char)(c - ('a' - 'A')) : c;
    }
    upper[stem_len] = '\0';
    for (size_t i = 0; i < sizeof(dev_names) / sizeof(dev_names[0]); i++) {
      if (strcmp(upper, dev_names[i]) == 0)
        return 0;
    }
  }
#endif
  return 1;
}

static int sb_path_matches_one(const char *norm_path, const char *rule_raw) {
  char norm_rule[4096];
  if (sb_normalize_path(rule_raw, norm_rule, sizeof(norm_rule)) != 0)
    return 0;
  size_t rlen = strlen(norm_rule);
  size_t plen = strlen(norm_path);
  if (rlen == 0 || plen < rlen)
    return 0;
  for (size_t i = 0; i < rlen; i++) {
#ifdef _WIN32
    if (sb_ascii_tolower((unsigned char)norm_path[i]) !=
        sb_ascii_tolower((unsigned char)norm_rule[i]))
      return 0;
#else
    if (norm_path[i] != norm_rule[i])
      return 0;
#endif
  }
  return plen == rlen || norm_path[rlen] == '/' ||
         (rlen == 1 && norm_rule[0] == '/');
}

/* Where an existing path really is, links followed; 0 when it is not there. */
static int sb_real_path(const char *path, char *out, size_t cap) {
#ifdef _WIN32
  wchar_t real[4096], *wide = win_wide(path);
  HANDLE h = wide ? CreateFileW(wide, 0,
                                FILE_SHARE_READ | FILE_SHARE_WRITE |
                                    FILE_SHARE_DELETE,
                                NULL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS,
                                NULL)
                  : INVALID_HANDLE_VALUE;
  free(wide);
  if (h == INVALID_HANDLE_VALUE)
    return 0;
  DWORD n = GetFinalPathNameByHandleW(h, real, 4096, 0);
  CloseHandle(h);
  if (n == 0 || n >= 4096)
    return 0;
  /* \\?\C:\x is C:\x, and \\?\UNC\server\x is \\server\x */
  wchar_t *plain = real;
  if (wcsncmp(real, L"\\\\?\\UNC\\", 8) == 0) {
    plain = real + 6;
    *plain = L'\\';
  } else if (wcsncmp(real, L"\\\\?\\", 4) == 0) {
    plain = real + 4;
  }
  return win_fit(plain, out, cap) > 0;
#elif defined(__wasm__)
  (void)path;
  (void)out;
  (void)cap;
  return 0;
#else
  char *real = realpath(path, NULL);
  size_t len = real ? strlen(real) : cap;
  if (len < cap)
    memcpy(out, real, len + 1);
  free(real);
  return len < cap;
#endif
}

/* The path with every link on the way followed. What does not exist yet is
 * named after the folder that does. */
static void sb_resolve_path(const char *raw, char *out, size_t cap) {
  char full[4096], real[4096], whole[8200];
#ifdef _WIN32
  if (win_full_path(raw, (DWORD)sizeof(full), full) == 0 ||
      sb_normalize_path(full, whole, sizeof(full)) != 0)
    snprintf(whole, sizeof(full), "%s", raw);
  snprintf(full, sizeof(full), "%.4095s", whole);
#else
  snprintf(full, sizeof(full), "%s%s", *raw == '/' ? "" : "./", raw);
#endif
  size_t len = strlen(full);
  while (len > 0) {
    char next = full[len];
    full[len] = '\0';
    int drive = len == 2 && full[1] == ':';
    int found = sb_real_path(drive ? strcat(full, "/") : full, real, sizeof(real));
    full[len] = next;
    if (found) {
      snprintf(whole, sizeof(whole), "%s/%s", strcmp(real, "/") == 0 ? "" : real,
               full + len + (next == '/'));
      if (sb_normalize_path(whole, out, cap) == 0)
        return;
      break;
    }
    while (len > 0 && full[len - 1] != '/')
      len--;
    len -= len > 0; /* the slash */
  }
  if (sb_normalize_path(full, out, cap) != 0 && cap > 0)
    out[0] = '\0';
}

/* Whether the list names the path or a folder it is in. A rule that refuses
 * (`as_written`) also holds for the path as the program wrote it. */
static int sb_list_matches_path(const IrisSandboxList *list, const char *path,
                                int as_written) {
  char norm[4096], resolved[4096], rule[4096];
  if (list->count == 0 || sb_normalize_path(path, norm, sizeof(norm)) != 0)
    return 0;
  sb_resolve_path(path, resolved, sizeof(resolved));
  for (size_t i = 0; i < list->count; i++) {
    if (as_written && sb_path_matches_one(norm, list->items[i]))
      return 1;
    sb_resolve_path(list->items[i], rule, sizeof(rule));
    if (resolved[0] && rule[0] && sb_path_matches_one(resolved, rule))
      return 1;
  }
  return 0;
}

/* Whether anything at all is forbidden or limited. */
static int sb_in_force(void) {
  return !iris_sb.allow_fs_read || !iris_sb.allow_fs_write ||
         !iris_sb.allow_network || !iris_sb.allow_ffi ||
         !iris_sb.allow_process || iris_sb.max_file_write_bytes > 0 ||
         iris_sb.max_open_files > 0 || iris_sb.max_connections > 0 ||
         iris_sb.fs_read_allow.count || iris_sb.fs_write_allow.count ||
         iris_sb.fs_block.count || iris_sb.net_allow.count ||
         iris_sb.net_block.count || iris_sb.ffi_allow.count;
}

static void sb_extract_host(const char *raw, char *out, size_t cap) {
  if (!raw || cap == 0) {
    if (cap)
      out[0] = '\0';
    return;
  }
  const char *p = raw;
  if (strncmp(p, "http://", 7) == 0)
    p += 7;
  else if (strncmp(p, "https://", 8) == 0)
    p += 8;
  /* What stands before an `@` is a user name, not the host. */
  for (const char *c = p; *c && *c != '/' && *c != '?' && *c != '#'; c++)
    if (*c == '@')
      p = c + 1;
  if (*p == '[') {
    p++;
    const char *end = strchr(p, ']');
    size_t len = end ? (size_t)(end - p) : strlen(p);
    if (len >= cap)
      len = cap - 1;
    memcpy(out, p, len);
    out[len] = '\0';
    return;
  }
  size_t len = 0;
  while (p[len] && p[len] != '/' && p[len] != ':' && p[len] != '?' &&
         p[len] != '#')
    len++;
  if (len >= cap)
    len = cap - 1;
  while (len > 0 && p[len - 1] == '.') /* `host.` is `host` */
    len--;
  memcpy(out, p, len);
  out[len] = '\0';
}

static int sb_host_matches_list(const IrisSandboxList *list,
                                const char *host_raw) {
  char host[512];
  sb_extract_host(host_raw, host, sizeof(host));
  if (!host[0])
    return 0;
  size_t hlen = strlen(host);
  for (size_t i = 0; i < list->count; i++) {
    const char *rule = list->items[i];
    size_t rlen = strlen(rule);
    if (rlen == 0)
      continue;
    if (sb_strcasecmp(host, rule) == 0)
      return 1;
    if (hlen > rlen && sb_strcasecmp(host + (hlen - rlen), rule) == 0 &&
        (rule[0] == '.' || host[hlen - rlen - 1] == '.')) {
      return 1;
    }
  }
  return 0;
}

static void sb_reset_defaults_locked(int allow_all) {
  sb_list_clear(&iris_sb.fs_read_allow);
  sb_list_clear(&iris_sb.fs_write_allow);
  sb_list_clear(&iris_sb.fs_block);
  sb_list_clear(&iris_sb.net_allow);
  sb_list_clear(&iris_sb.net_block);
  sb_list_clear(&iris_sb.ffi_allow);
  iris_sb.allow_fs_read = allow_all;
  iris_sb.allow_fs_write = allow_all;
  iris_sb.allow_network = allow_all;
  iris_sb.allow_ffi = allow_all;
  iris_sb.allow_process = allow_all;
  iris_sb.max_file_write_bytes = 0;
  iris_sb.max_open_files = 0;
  iris_sb.max_connections = 0;
}

static void sb_apply_spec_locked(const char *spec) {
  if (!spec)
    return;
  sb_reset_defaults_locked(1);
  const char *p = spec;
  while (*p) {
    const char *nl = strchr(p, '\n');
    size_t len = nl ? (size_t)(nl - p) : strlen(p);
    while (len > 0 && p[len - 1] == '\r')
      len--;
    if (len > 0) {
      char *line = (char *)malloc(len + 1);
      if (line) {
        memcpy(line, p, len);
        line[len] = '\0';
        char *eq = strchr(line, '=');
        if (eq) {
          *eq = '\0';
          const char *k = line;
          const char *v = eq + 1;
          if (strcmp(k, "allow_fs_read") == 0)
            iris_sb.allow_fs_read = atoi(v) != 0;
          else if (strcmp(k, "allow_fs_write") == 0)
            iris_sb.allow_fs_write = atoi(v) != 0;
          else if (strcmp(k, "allow_network") == 0)
            iris_sb.allow_network = atoi(v) != 0;
          else if (strcmp(k, "allow_ffi") == 0)
            iris_sb.allow_ffi = atoi(v) != 0;
          else if (strcmp(k, "allow_process") == 0)
            iris_sb.allow_process = atoi(v) != 0;
          else if (strcmp(k, "max_file_write_bytes") == 0)
            iris_sb.max_file_write_bytes = strtoll(v, NULL, 10);
          else if (strcmp(k, "max_open_files") == 0)
            iris_sb.max_open_files = strtoll(v, NULL, 10);
          else if (strcmp(k, "max_connections") == 0)
            iris_sb.max_connections = strtoll(v, NULL, 10);
          else if (strcmp(k, "fs_read_allow") == 0)
            sb_list_push(&iris_sb.fs_read_allow, v);
          else if (strcmp(k, "fs_write_allow") == 0)
            sb_list_push(&iris_sb.fs_write_allow, v);
          else if (strcmp(k, "fs_block") == 0)
            sb_list_push(&iris_sb.fs_block, v);
          else if (strcmp(k, "net_allow") == 0)
            sb_list_push(&iris_sb.net_allow, v);
          else if (strcmp(k, "net_block") == 0)
            sb_list_push(&iris_sb.net_block, v);
          else if (strcmp(k, "ffi_allow") == 0)
            sb_list_push(&iris_sb.ffi_allow, v);
        }
        free(line);
      }
    }
    p = nl ? nl + 1 : p + strlen(p);
  }
}

static void sb_ensure_init_locked(void) {
  if (iris_sb.initialized)
    return;
  iris_sb.initialized = 1;
  if (iris_sb.locked)
    return;
  const char *spec = getenv("IRIS_SECURITY_POLICY");
  if (spec && *spec) {
    sb_apply_spec_locked(spec);
    return;
  }
  const char *env = getenv("IRIS_SANDBOX");
  if (env && (strcmp(env, "1") == 0 || sb_strcasecmp(env, "true") == 0)) {
    sb_reset_defaults_locked(0);
  }
}

void iris_sandbox_sync_env(void) {
  pthread_mutex_lock(&iris_sandbox_mu);
  if (!iris_sb.locked) {
    iris_sb.initialized = 0;
    sb_ensure_init_locked();
  }
  pthread_mutex_unlock(&iris_sandbox_mu);
}

void iris_sandbox_set_policy(int allow_fs, int allow_net, int allow_ffi) {
  iris_sandbox_set_profile(allow_fs, allow_fs, allow_net, allow_ffi, allow_ffi,
                           0);
}

void iris_sandbox_set_profile(int allow_fs_read, int allow_fs_write,
                              int allow_network, int allow_ffi,
                              int allow_process, int lock_policy) {
  pthread_mutex_lock(&iris_sandbox_mu);
  sb_reset_defaults_locked(1);
  iris_sb.initialized = 1;
  if (lock_policy)
    iris_sb.locked = 1;
  iris_sb.allow_fs_read = allow_fs_read ? 1 : 0;
  iris_sb.allow_fs_write = allow_fs_write ? 1 : 0;
  iris_sb.allow_network = allow_network ? 1 : 0;
  iris_sb.allow_ffi = allow_ffi ? 1 : 0;
  iris_sb.allow_process = allow_process ? 1 : 0;
  pthread_mutex_unlock(&iris_sandbox_mu);
}

void iris_sandbox_set_policy_spec(const char *spec, int lock_policy) {
  pthread_mutex_lock(&iris_sandbox_mu);
  iris_sb.initialized = 1;
  if (spec && *spec)
    sb_apply_spec_locked(spec);
  else
    sb_reset_defaults_locked(1);
  if (lock_policy)
    iris_sb.locked = 1;
  pthread_mutex_unlock(&iris_sandbox_mu);
}

static int sb_check_fs_path_locked(const char *path, int is_write,
                                   int64_t bytes, char *err, size_t err_cap) {
  sb_ensure_init_locked();
  if (is_write && !iris_sb.allow_fs_write) {
    snprintf(err, err_cap, "filesystem write denied: %s",
             path ? path : "<null>");
    return 1;
  }
  if (!is_write && !iris_sb.allow_fs_read) {
    snprintf(err, err_cap, "filesystem read denied: %s",
             path ? path : "<null>");
    return 1;
  }
  /* Without a policy a program may name any path, `..` and devices too. */
  if (!path || (sb_in_force() && !sb_path_is_safe(path))) {
    snprintf(err, err_cap, "path traversal or unsafe path blocked: %s",
             path ? path : "<null>");
    return 1;
  }
  if (is_write && iris_sb.max_file_write_bytes > 0 &&
      bytes > iris_sb.max_file_write_bytes) {
    snprintf(err, err_cap,
             "write size %lld exceeds security limit %lld bytes: %s",
             (long long)bytes, (long long)iris_sb.max_file_write_bytes, path);
    return 1;
  }
  if (sb_list_matches_path(&iris_sb.fs_block, path, 1)) {
    snprintf(err, err_cap, "filesystem %s blocked by policy: %s",
             is_write ? "write" : "read", path);
    return 1;
  }
  const IrisSandboxList *allow =
      is_write ? &iris_sb.fs_write_allow : &iris_sb.fs_read_allow;
  if (allow->count > 0 && !sb_list_matches_path(allow, path, 0)) {
    snprintf(err, err_cap, "filesystem %s outside allowlist: %s",
             is_write ? "write" : "read", path);
    return 1;
  }
  return 0;
}

int iris_sandbox_check_fs_read(const char *path) {
  char err[512];
  pthread_mutex_lock(&iris_sandbox_mu);
  int denied = sb_check_fs_path_locked(path, 0, 0, err, sizeof(err));
  pthread_mutex_unlock(&iris_sandbox_mu);
  return denied;
}

int iris_sandbox_check_fs_write(const char *path) {
  return iris_sandbox_check_fs_write_bytes(path, 0);
}

int iris_sandbox_check_fs_write_bytes(const char *path, int64_t bytes) {
  char err[512];
  pthread_mutex_lock(&iris_sandbox_mu);
  int denied = sb_check_fs_path_locked(path, 1, bytes, err, sizeof(err));
  pthread_mutex_unlock(&iris_sandbox_mu);
  return denied;
}

int iris_sandbox_check_network(const char *host) {
  pthread_mutex_lock(&iris_sandbox_mu);
  sb_ensure_init_locked();
  int denied = 0;
  if (!iris_sb.allow_network)
    denied = 1;
  else if (host && *host) {
    if (sb_host_matches_list(&iris_sb.net_block, host))
      denied = 1;
    else if (iris_sb.net_allow.count > 0 &&
             !sb_host_matches_list(&iris_sb.net_allow, host))
      denied = 1;
  }
  pthread_mutex_unlock(&iris_sandbox_mu);
  return denied;
}

int iris_sandbox_check_ffi(const char *lib_path) {
  pthread_mutex_lock(&iris_sandbox_mu);
  sb_ensure_init_locked();
  int denied = 0;
  if (!iris_sb.allow_ffi)
    denied = 1;
  else if (lib_path && iris_sb.ffi_allow.count > 0 &&
           !sb_list_matches_path(&iris_sb.ffi_allow, lib_path, 1)) {
    denied = 1;
  }
  pthread_mutex_unlock(&iris_sandbox_mu);
  return denied;
}

int iris_sandbox_check_process(const char *cmd) {
  (void)cmd;
  pthread_mutex_lock(&iris_sandbox_mu);
  sb_ensure_init_locked();
  int denied = !iris_sb.allow_process;
  pthread_mutex_unlock(&iris_sandbox_mu);
  return denied;
}

void iris_sandbox_require_fs_read(const char *path) {
  char err[512] = {0};
  pthread_mutex_lock(&iris_sandbox_mu);
  int denied = sb_check_fs_path_locked(path, 0, 0, err, sizeof(err));
  pthread_mutex_unlock(&iris_sandbox_mu);
  if (denied)
    iris_runtime_error("E0407", "%s", err);
}

void iris_sandbox_require_fs_write(const char *path) {
  iris_sandbox_require_fs_write_bytes(path, 0);
}

void iris_sandbox_require_fs_write_bytes(const char *path, int64_t bytes) {
  char err[512] = {0};
  pthread_mutex_lock(&iris_sandbox_mu);
  int denied = sb_check_fs_path_locked(path, 1, bytes, err, sizeof(err));
  pthread_mutex_unlock(&iris_sandbox_mu);
  if (denied)
    iris_runtime_error("E0407", "%s", err);
}

void iris_sandbox_require_network(const char *host) {
  if (iris_sandbox_check_network(host) != 0) {
    iris_runtime_error("E0407", "network access denied: %s",
                       host ? host : "<network>");
  }
}

void iris_sandbox_require_ffi(const char *lib_path) {
  if (iris_sandbox_check_ffi(lib_path) != 0) {
    iris_runtime_error("E0407", "FFI access denied: %s",
                       lib_path ? lib_path : "<ffi>");
  }
}

void iris_sandbox_require_process(const char *cmd) {
  if (iris_sandbox_check_process(cmd) != 0) {
    iris_runtime_error("E0407", "process execution denied: %s",
                       cmd ? cmd : "<process>");
  }
}

static void iris_sandbox_require_url_network(const char *url) {
  char host[512];
  sb_extract_host(url, host, sizeof(host));
  iris_sandbox_require_network(host[0] ? host : (url ? url : "<url>"));
}

/* Whether some hosts are allowed and others not. */
static int iris_sandbox_has_host_rules(void) {
  pthread_mutex_lock(&iris_sandbox_mu);
  sb_ensure_init_locked();
  int rules = iris_sb.net_allow.count > 0 || iris_sb.net_block.count > 0;
  pthread_mutex_unlock(&iris_sandbox_mu);
  return rules;
}

static void iris_sandbox_require_network_enabled(void) {
  pthread_mutex_lock(&iris_sandbox_mu);
  sb_ensure_init_locked();
  int allowed = iris_sb.allow_network;
  pthread_mutex_unlock(&iris_sandbox_mu);
  if (!allowed) {
    iris_runtime_error("E0407", "network access denied by security policy");
  }
}

static void iris_sandbox_require_ffi_enabled(void) {
  pthread_mutex_lock(&iris_sandbox_mu);
  sb_ensure_init_locked();
  int allowed = iris_sb.allow_ffi;
  pthread_mutex_unlock(&iris_sandbox_mu);
  if (!allowed) {
    iris_runtime_error("E0407", "FFI access denied by security policy");
  }
}

static void iris_sandbox_require_open_slot(void) {
  char err[512] = {0};
  int denied = 0;
  pthread_mutex_lock(&iris_sandbox_mu);
  sb_ensure_init_locked();
  if (iris_sb.max_open_files > 0 &&
      iris_sb.open_files >= iris_sb.max_open_files) {
    snprintf(err, sizeof(err), "open file limit exceeded (%lld)",
             (long long)iris_sb.max_open_files);
    denied = 1;
  }
  pthread_mutex_unlock(&iris_sandbox_mu);
  if (denied)
    iris_runtime_error("E0407", "%s", err);
}

static void iris_sandbox_track_file_open(FILE *f, const char *path,
                                         int is_write) {
  if (!f)
    return;
  pthread_mutex_lock(&iris_sandbox_mu);
  if (iris_sb.tracked_files_count == iris_sb.tracked_files_cap) {
    size_t next =
        iris_sb.tracked_files_cap ? iris_sb.tracked_files_cap * 2 : 32;
    IrisSandboxOpenFile *grown = (IrisSandboxOpenFile *)realloc(
        iris_sb.tracked_files, next * sizeof(IrisSandboxOpenFile));
    if (grown) {
      iris_sb.tracked_files = grown;
      iris_sb.tracked_files_cap = next;
    }
  }
  if (iris_sb.tracked_files_count < iris_sb.tracked_files_cap) {
    iris_sb.tracked_files[iris_sb.tracked_files_count].handle = (void *)f;
    iris_sb.tracked_files[iris_sb.tracked_files_count].path =
        sb_strdup_raw(path);
    iris_sb.tracked_files[iris_sb.tracked_files_count].is_write = is_write;
    iris_sb.tracked_files_count++;
  }
  iris_sb.open_files++;
  pthread_mutex_unlock(&iris_sandbox_mu);
}

static void iris_sandbox_track_file_close(FILE *f) {
  if (!f)
    return;
  pthread_mutex_lock(&iris_sandbox_mu);
  for (size_t i = 0; i < iris_sb.tracked_files_count; i++) {
    if (iris_sb.tracked_files[i].handle == (void *)f) {
      free(iris_sb.tracked_files[i].path);
      iris_sb.tracked_files[i] =
          iris_sb.tracked_files[iris_sb.tracked_files_count - 1];
      iris_sb.tracked_files_count--;
      if (iris_sb.open_files > 0)
        iris_sb.open_files--;
      break;
    }
  }
  pthread_mutex_unlock(&iris_sandbox_mu);
}

static void iris_sandbox_require_file_handle_read(FILE *f) {
  char err[512] = {0};
  int denied = 0;
  pthread_mutex_lock(&iris_sandbox_mu);
  sb_ensure_init_locked();
  const char *path = NULL;
  for (size_t i = 0; i < iris_sb.tracked_files_count; i++) {
    if (iris_sb.tracked_files[i].handle == (void *)f) {
      path = iris_sb.tracked_files[i].path;
      break;
    }
  }
  if (path) {
    denied = sb_check_fs_path_locked(path, 0, 0, err, sizeof(err));
  } else if (!iris_sb.allow_fs_read) {
    snprintf(err, sizeof(err), "filesystem read denied");
    denied = 1;
  }
  pthread_mutex_unlock(&iris_sandbox_mu);
  if (denied)
    iris_runtime_error("E0407", "%s", err);
}

static void iris_sandbox_require_file_handle_write(FILE *f, int64_t bytes) {
  char err[512] = {0};
  int denied = 0;
  pthread_mutex_lock(&iris_sandbox_mu);
  sb_ensure_init_locked();
  const char *path = NULL;
  for (size_t i = 0; i < iris_sb.tracked_files_count; i++) {
    if (iris_sb.tracked_files[i].handle == (void *)f) {
      path = iris_sb.tracked_files[i].path;
      break;
    }
  }
  if (path) {
    denied = sb_check_fs_path_locked(path, 1, bytes, err, sizeof(err));
  } else if (!iris_sb.allow_fs_write) {
    snprintf(err, sizeof(err), "filesystem write denied");
    denied = 1;
  } else if (iris_sb.max_file_write_bytes > 0 &&
             bytes > iris_sb.max_file_write_bytes) {
    snprintf(err, sizeof(err),
             "write size %lld exceeds security limit %lld bytes",
             (long long)bytes, (long long)iris_sb.max_file_write_bytes);
    denied = 1;
  }
  pthread_mutex_unlock(&iris_sandbox_mu);
  if (denied)
    iris_runtime_error("E0407", "%s", err);
}

static void iris_sandbox_require_conn_open(const char *host) {
  char err[512] = {0};
  int denied = 0;
  pthread_mutex_lock(&iris_sandbox_mu);
  sb_ensure_init_locked();
  if (!iris_sb.allow_network) {
    snprintf(err, sizeof(err), "network access denied: %s",
             host ? host : "<network>");
    denied = 1;
  } else if (host && *host) {
    if (sb_host_matches_list(&iris_sb.net_block, host) ||
        (iris_sb.net_allow.count > 0 &&
         !sb_host_matches_list(&iris_sb.net_allow, host))) {
      snprintf(err, sizeof(err), "network access denied: %s", host);
      denied = 1;
    }
  }
  if (!denied && iris_sb.max_connections > 0 &&
      iris_sb.open_connections >= iris_sb.max_connections) {
    snprintf(err, sizeof(err), "network connection limit exceeded (%lld)",
             (long long)iris_sb.max_connections);
    denied = 1;
  }
  pthread_mutex_unlock(&iris_sandbox_mu);
  if (denied)
    iris_runtime_error("E0407", "%s", err);
}

static void iris_sandbox_track_conn_open(int64_t fd) {
  if (fd < 0)
    return;
  pthread_mutex_lock(&iris_sandbox_mu);
  if (iris_sb.tracked_conns_count == iris_sb.tracked_conns_cap) {
    size_t next =
        iris_sb.tracked_conns_cap ? iris_sb.tracked_conns_cap * 2 : 32;
    int64_t *grown =
        (int64_t *)realloc(iris_sb.tracked_conns, next * sizeof(int64_t));
    if (grown) {
      iris_sb.tracked_conns = grown;
      iris_sb.tracked_conns_cap = next;
    }
  }
  if (iris_sb.tracked_conns_count < iris_sb.tracked_conns_cap) {
    iris_sb.tracked_conns[iris_sb.tracked_conns_count++] = fd;
  }
  iris_sb.open_connections++;
  pthread_mutex_unlock(&iris_sandbox_mu);
}

static void iris_sandbox_track_conn_close(int64_t fd) {
  pthread_mutex_lock(&iris_sandbox_mu);
  for (size_t i = 0; i < iris_sb.tracked_conns_count; i++) {
    if (iris_sb.tracked_conns[i] == fd) {
      iris_sb.tracked_conns[i] =
          iris_sb.tracked_conns[iris_sb.tracked_conns_count - 1];
      iris_sb.tracked_conns_count--;
      if (iris_sb.open_connections > 0)
        iris_sb.open_connections--;
      break;
    }
  }
  pthread_mutex_unlock(&iris_sandbox_mu);
}

static void iris_sandbox_verify_accepted_peer(int64_t fd) {
#ifdef __IRIS_WASM_STUB
  (void)fd;
#else
  struct sockaddr_storage addr;
  char peer[INET6_ADDRSTRLEN] = {0};
#ifdef _WIN32
  if (!iris_load_ws2())
    return;
  int alen = (int)sizeof(addr);
  if (p_getpeername((SOCKET)fd, (struct sockaddr *)&addr, &alen) != 0)
    return;
#else
  socklen_t alen = (socklen_t)sizeof(addr);
  if (getpeername((int)fd, (struct sockaddr *)&addr, &alen) != 0)
    return;
#endif
  if (addr.ss_family == AF_INET) {
    const struct sockaddr_in *s4 = (const struct sockaddr_in *)&addr;
#ifdef _WIN32
    p_inet_ntop(AF_INET, (void *)&s4->sin_addr, peer, sizeof(peer));
#else
    inet_ntop(AF_INET, (void *)&s4->sin_addr, peer, sizeof(peer));
#endif
  } else if (addr.ss_family == AF_INET6) {
    const struct sockaddr_in6 *s6 = (const struct sockaddr_in6 *)&addr;
#ifdef _WIN32
    p_inet_ntop(AF_INET6, (void *)&s6->sin6_addr, peer, sizeof(peer));
#else
    inet_ntop(AF_INET6, (void *)&s6->sin6_addr, peer, sizeof(peer));
#endif
  }
  if (peer[0] && iris_sandbox_check_network(peer) != 0) {
#ifdef _WIN32
    p_closesocket((SOCKET)fd);
#else
    close((int)fd);
#endif
    iris_runtime_error("E0407", "network peer denied: %s", peer);
  }
#endif
}

/* ---------------------------------------------------------------------------
 * Enum Variant Helpers
 * ---------------------------------------------------------------------------
 */

IrisVal *iris_make_variant_1(int64_t tag, IrisVal *f0) {
  IrisVal *v = (IrisVal *)xmalloc(sizeof(IrisVal) + sizeof(IrisEnum) +
                                  sizeof(IrisVal *));
  v->tag = IRIS_TAG_ENUM;
  v->vflags = IRIS_VFLAG_INLINE_ENUM;
  IrisEnum *e = (IrisEnum *)(v + 1);
  IrisVal **fields = (IrisVal **)(e + 1);
  if (f0)
    iris_retain(f0);
  e->tag = tag;
  e->fields = fields;
  e->len = 1;
  fields[0] = f0;
  v->ptr = e;
  return v;
}

IrisVal *iris_make_variant_2(int64_t tag, IrisVal *f0, IrisVal *f1) {
  IrisVal *v = (IrisVal *)xmalloc(sizeof(IrisVal) + sizeof(IrisEnum) +
                                  2u * sizeof(IrisVal *));
  v->tag = IRIS_TAG_ENUM;
  v->vflags = IRIS_VFLAG_INLINE_ENUM;
  IrisEnum *e = (IrisEnum *)(v + 1);
  IrisVal **fields = (IrisVal **)(e + 1);
  if (f0)
    iris_retain(f0);
  if (f1)
    iris_retain(f1);
  e->tag = tag;
  e->fields = fields;
  e->len = 2;
  fields[0] = f0;
  fields[1] = f1;
  v->ptr = e;
  return v;
}

static inline void iris_mark_new_variant_owned(IrisVal *v) {
  IrisAllocHeader *hdr = iris_hdr(v);
  hdr->tracked_rc = 1;
  hdr->kind = IRIS_RC_BOXED;
  hdr->rc = 1;
  hdr->color = RC_COLOR_BLACK;
  gc_count_new();
  IrisUiPool *ap = iris_active_ui_pool;
  if (ap && !iris_ui_pool_owns(ap, v)) {
    iris_ui_pool_ext_add(ap, v, IRIS_RC_BOXED, 1);
  }
}

IrisVal *iris_make_variant_1_owned(int64_t tag, IrisVal *f0) {
  IrisVal *v = (IrisVal *)xmalloc(sizeof(IrisVal) + sizeof(IrisEnum) +
                                  sizeof(IrisVal *));
  v->tag = IRIS_TAG_ENUM;
  v->vflags = IRIS_VFLAG_INLINE_ENUM;
  IrisEnum *e = (IrisEnum *)(v + 1);
  IrisVal **fields = (IrisVal **)(e + 1);
  e->tag = tag;
  e->fields = fields;
  e->len = 1;
  fields[0] = f0;
  v->ptr = e;
  iris_mark_new_variant_owned(v);
  return v;
}

IrisVal *iris_make_variant_2_owned(int64_t tag, IrisVal *f0, IrisVal *f1) {
  IrisVal *v = (IrisVal *)xmalloc(sizeof(IrisVal) + sizeof(IrisEnum) +
                                  2u * sizeof(IrisVal *));
  v->tag = IRIS_TAG_ENUM;
  v->vflags = IRIS_VFLAG_INLINE_ENUM;
  IrisEnum *e = (IrisEnum *)(v + 1);
  IrisVal **fields = (IrisVal **)(e + 1);
  e->tag = tag;
  e->fields = fields;
  e->len = 2;
  fields[0] = f0;
  fields[1] = f1;
  v->ptr = e;
  iris_mark_new_variant_owned(v);
  return v;
}

IrisVal *iris_make_variant(int64_t tag, int32_t nfields, ...) {
  if (nfields <= 0) {
    IrisVal *v = iris_alloc_val(IRIS_TAG_ENUM);
    v->ptr = NULL;
    return v;
  }
  IrisVal *v = (IrisVal *)xmalloc(sizeof(IrisVal) + sizeof(IrisEnum) +
                                  (size_t)nfields * sizeof(IrisVal *));
  v->tag = IRIS_TAG_ENUM;
  v->vflags = IRIS_VFLAG_INLINE_ENUM;
  IrisEnum *e = (IrisEnum *)(v + 1);
  IrisVal **fields = (IrisVal **)(e + 1);
  va_list args;
  va_start(args, nfields);
  for (int i = 0; i < nfields; i++) {
    IrisVal *fv = va_arg(args, IrisVal *);
    if (fv)
      iris_retain(fv);
    fields[i] = fv;
  }
  va_end(args);
  e->tag = tag;
  e->fields = fields;
  e->len = (size_t)nfields;
  v->ptr = e;
  return v;
}

int64_t iris_get_variant_tag(IrisVal *v) {
  if (!v)
    return 0;

  // Hybrid enum representation:
  // 1) unit/tag-only enums may be passed as immediate tags cast to pointers
  // 2) payload enums are boxed IRIS_TAG_ENUM values
  uintptr_t raw = (uintptr_t)v;
  if (raw <= (uintptr_t)0xFFFF) {
    return (int64_t)raw;
  }

  if (v->tag == IRIS_TAG_ENUM) {
    IrisEnum *e = (IrisEnum *)v->ptr;
    return e ? e->tag : 0;
  }

  // Boxed integer fallback for tag-only values that traveled through
  // containers.
  if (v->tag == IRIS_TAG_I64) {
    return v->i64;
  }
  if (v->tag == IRIS_TAG_I32) {
    return (int64_t)v->i32;
  }

  return 0;
}

IrisVal *iris_extract_variant_field(IrisVal *v, int64_t field_idx) {
  if (!v)
    return NULL;

  // Immediate tag-only variants carry no payload fields.
  if ((uintptr_t)v <= (uintptr_t)0xFFFF)
    return NULL;

  if (v->tag != IRIS_TAG_ENUM || !v->ptr)
    return NULL;
  IrisEnum *e = (IrisEnum *)v->ptr;
  if ((size_t)field_idx >= e->len)
    return NULL;
  return e->fields[field_idx];
}

// ── Adaptive AI runtime (std.adaptive) ────────────────────────────────────

struct IrisAdaptiveState {
  char *name;
  double *params;
  int64_t n_params;
  double learning_rate;
  double risk_threshold;
  double retrain_threshold;
  int64_t min_obs_retrain;
  int64_t obs_count;
  double mean_err;
  double m2;
  /* Largest |error| seen. Previously never tracked, so `risk_max_error`
   * reported the *mean* instead -- a strictly smaller number, in the module
   * whose job is deciding when it is safe to act. See known-issues #34. */
  double max_err;
  /* Observations whose |error| exceeded `risk_threshold`. Previously
   * `risk_errors` reported the observation count instead. */
  int64_t err_count;
  double last_prediction;
  int initialized;
  struct IrisAdaptiveState *next; /* of the states that are not freed yet */
};

// ── Internal implementations (IrisAdaptiveState*) ──────────────────────────

IrisAdaptiveState *iris_adaptive_new_impl(const char *name, int64_t n_params,
                                          double learning_rate,
                                          double risk_threshold) {
  IrisAdaptiveState *s =
      (IrisAdaptiveState *)xmalloc(sizeof(IrisAdaptiveState));
  s->name = name ? xstrdup(name) : xstrdup("adaptive");
  s->n_params = n_params;
  s->params =
      (double *)xcalloc((size_t)(n_params > 0 ? n_params : 1), sizeof(double));
  s->learning_rate = learning_rate > 0.0 ? learning_rate : 0.01;
  s->risk_threshold = risk_threshold > 0.0 ? risk_threshold : 2.0;
  s->retrain_threshold = 0.05;
  s->min_obs_retrain = 10;
  s->obs_count = 0;
  s->mean_err = 0.0;
  s->m2 = 0.0;
  s->max_err = 0.0;
  s->err_count = 0;
  s->last_prediction = 0.0;
  s->initialized = 1;
  return s;
}

void iris_adaptive_free_impl(IrisAdaptiveState *state) {
  if (!state)
    return;
  if (state->name)
    xfree(state->name);
  if (state->params)
    xfree(state->params);
  xfree(state);
}

const char *iris_adaptive_name_impl(IrisAdaptiveState *state) {
  return state ? state->name : "";
}

double iris_adaptive_get_param_impl(IrisAdaptiveState *state, int64_t idx) {
  if (!state || idx < 0 || idx >= state->n_params)
    return 0.0;
  return state->params[idx];
}

void iris_adaptive_set_param_impl(IrisAdaptiveState *state, int64_t idx,
                                  double value) {
  if (!state || idx < 0 || idx >= state->n_params)
    return;
  state->params[idx] = value;
}

int64_t iris_adaptive_n_params_impl(IrisAdaptiveState *state) {
  return state ? state->n_params : 0;
}

double iris_adaptive_learning_rate_impl(IrisAdaptiveState *state) {
  return state ? state->learning_rate : 0.0;
}

void iris_adaptive_set_learning_rate_impl(IrisAdaptiveState *state, double lr) {
  if (state)
    state->learning_rate = lr > 0.0 ? lr : 0.001;
}

void iris_adaptive_observe_impl(IrisAdaptiveState *state, const double *inputs,
                                int64_t n_inputs, double target) {
  if (!state || !inputs || n_inputs <= 0)
    return;
  double pred = iris_adaptive_predict_impl(state, inputs, n_inputs);
  double error = pred - target;
  state->last_prediction = pred;
  iris_adaptive_record_error_impl(state, error);
  double lr = state->learning_rate;
  for (int64_t i = 0; i < n_inputs && i < state->n_params; i++) {
    state->params[i] -= lr * error * inputs[i];
  }
}

double iris_adaptive_predict_impl(IrisAdaptiveState *state,
                                  const double *inputs, int64_t n_inputs) {
  if (!state || !inputs)
    return 0.0;
  double pred = 0.0;
  for (int64_t i = 0; i < n_inputs && i < state->n_params; i++) {
    pred += state->params[i] * inputs[i];
  }
  return pred;
}

double iris_adaptive_train_batch_impl(IrisAdaptiveState *state,
                                      const double *inputs, int64_t n_samples,
                                      int64_t n_features,
                                      const double *targets) {
  if (!state || !inputs || !targets || n_samples <= 0)
    return 0.0;
  double total_loss = 0.0;
  for (int64_t b = 0; b < n_samples; b++) {
    const double *row = inputs + b * n_features;
    double pred = iris_adaptive_predict_impl(state, row, n_features);
    double error = pred - targets[b];
    total_loss += error * error;
    double lr = state->learning_rate;
    for (int64_t i = 0; i < n_features && i < state->n_params; i++) {
      state->params[i] -= lr * error * row[i];
    }
  }
  state->last_prediction = total_loss / (double)n_samples;
  return state->last_prediction;
}

void iris_adaptive_record_error_impl(IrisAdaptiveState *state, double error) {
  if (!state)
    return;
  state->obs_count++;
  double delta = error - state->mean_err;
  state->mean_err += delta / (double)state->obs_count;
  double delta2 = error - state->mean_err;
  state->m2 += delta * delta2;
  /* Track what `risk_max_error` and `risk_errors` claim to report. */
  double abs_err = fabs(error);
  if (abs_err > state->max_err)
    state->max_err = abs_err;
  if (abs_err > state->risk_threshold)
    state->err_count++;
}

IrisRiskMetrics iris_adaptive_get_risk_impl(IrisAdaptiveState *state) {
  IrisRiskMetrics m;
  m.mean_error = state ? state->mean_err : 0.0;
  m.max_error = state ? state->max_err : 0.0;
  m.observations = state ? state->obs_count : 0;
  m.errors = state ? state->err_count : 0;
  m.last_risk = 0.0;
  m.confidence = 1.0;
  if (state && state->obs_count > 1) {
    double variance = state->m2 / (double)(state->obs_count - 1);
    double std_dev = sqrt(variance);
    double risk_score = std_dev + fabs(state->mean_err);
    m.last_risk = risk_score > 1.0 ? 1.0 : risk_score;
    m.confidence = std_dev > 0.0 ? exp(-fabs(state->mean_err) / std_dev) : 1.0;
    if (m.confidence > 1.0)
      m.confidence = 1.0;
  }
  return m;
}

int iris_adaptive_is_unsafe_impl(IrisAdaptiveState *state) {
  if (!state)
    return 0;
  IrisRiskMetrics m = iris_adaptive_get_risk_impl(state);
  /* This used a hardcoded 0.5 and ignored `risk_threshold` entirely, so
   * `adaptive_set_risk_threshold` had no effect on the only guard anyone
   * calls: a caller set a threshold, saw a guard, and got a guard answering a
   * different question. `last_risk` is clamped to 1.0, so a threshold above
   * that would make the risk arm unreachable -- it is clamped to the same
   * range the score lives in. See known-issues #34. */
  double threshold = state->risk_threshold;
  if (threshold <= 0.0)
    threshold = 0.5;
  if (threshold > 1.0)
    threshold = 1.0;
  return m.last_risk > threshold || m.confidence < 0.3;
}

void iris_adaptive_set_risk_threshold_impl(IrisAdaptiveState *state,
                                           double threshold) {
  if (state)
    state->risk_threshold = threshold > 0.0 ? threshold : 1.0;
}

IrisUncertainty iris_adaptive_predict_with_uncertainty_impl(
    IrisAdaptiveState *state, const double *inputs, int64_t n_inputs) {
  IrisUncertainty u;
  u.mean = iris_adaptive_predict_impl(state, inputs, n_inputs);
  u.variance = 1.0;
  u.lower_95 = u.mean - 1.96;
  u.upper_95 = u.mean + 1.96;
  u.confidence = 0.5;
  if (state && state->obs_count > 1) {
    u.variance = state->m2 / (double)(state->obs_count - 1);
    double std_dev = sqrt(u.variance);
    u.lower_95 = u.mean - 1.96 * std_dev;
    u.upper_95 = u.mean + 1.96 * std_dev;
    u.confidence = std_dev > 0.0 ? exp(-fabs(u.mean) / std_dev) : 0.5;
    if (u.confidence > 1.0)
      u.confidence = 1.0;
  }
  return u;
}

double iris_adaptive_uncertainty_bayes_update_impl(IrisAdaptiveState *state,
                                                   double prior_mean,
                                                   double prior_var,
                                                   double observation,
                                                   double obs_var) {
  if (!state)
    return 0.0;
  /*
   * Normal-normal conjugate update, treating `observation` as one new datum
   * on top of the state's accumulated error statistics.
   *
   * This previously computed a posterior from the accumulated data only and
   * then returned `posterior_mean + observation`. That is not a posterior:
   * with no accumulated data it returned `prior_mean + observation`, where a
   * Bayesian update with no data must return the prior mean, and the result
   * grew without bound as observations arrived. The `observation` argument
   * was never actually folded into the update. Since this value is what an
   * adaptive system uses to decide whether it is confident enough to act, a
   * posterior that is not a posterior is a live hazard. See known-issues #30.
   */
  if (prior_var <= 0.0)
    prior_var = 1.0;
  if (obs_var <= 0.0)
    obs_var = 1.0;
  double n = (double)state->obs_count;
  double posterior_precision = 1.0 / prior_var + (n + 1.0) / obs_var;
  if (posterior_precision <= 0.0)
    posterior_precision = 1.0;
  double data_sum = n * state->mean_err + observation;
  return (prior_mean / prior_var + data_sum / obs_var) / posterior_precision;
}

int iris_adaptive_should_retrain_impl(IrisAdaptiveState *state) {
  if (!state)
    return 0;
  if (state->obs_count < state->min_obs_retrain)
    return 0;
  return fabs(state->mean_err) > state->retrain_threshold;
}

double iris_adaptive_auto_retrain_impl(IrisAdaptiveState *state,
                                       const double *inputs, int64_t n_samples,
                                       int64_t n_features,
                                       const double *targets) {
  if (!state)
    return 0.0;
  if (!iris_adaptive_should_retrain_impl(state)) {
    return state->mean_err;
  }
  double loss = iris_adaptive_train_batch_impl(state, inputs, n_samples,
                                               n_features, targets);
  iris_adaptive_reset_stats_impl(state);
  return loss;
}

void iris_adaptive_set_retrain_threshold_impl(IrisAdaptiveState *state,
                                              double threshold) {
  if (state)
    state->retrain_threshold = threshold > 0.0 ? threshold : 0.01;
}

void iris_adaptive_set_min_observations_for_retrain_impl(
    IrisAdaptiveState *state, int64_t n) {
  if (state)
    state->min_obs_retrain = n > 0 ? n : 1;
}

void iris_adaptive_adapt_threshold_impl(IrisAdaptiveState *state,
                                        double observed_error) {
  if (!state)
    return;
  double current = state->risk_threshold;
  double alpha = 0.1;
  double abs_err = fabs(observed_error);
  if (abs_err > current) {
    state->risk_threshold = current + alpha * (abs_err - current);
  } else {
    state->risk_threshold = current - alpha * (current - abs_err) * 0.5;
  }
  if (state->risk_threshold < 0.1)
    state->risk_threshold = 0.1;
  double error_rate = fabs(state->mean_err);
  if (state->obs_count > 0 && error_rate > 0.05) {
    state->learning_rate *= 1.01;
    if (state->learning_rate > 1.0)
      state->learning_rate = 1.0;
  } else if (state->obs_count > 10 && error_rate < 0.001) {
    state->learning_rate *= 0.99;
    if (state->learning_rate < 0.0001)
      state->learning_rate = 0.0001;
  }
}

double iris_adaptive_current_threshold_impl(IrisAdaptiveState *state) {
  return state ? state->risk_threshold : 0.0;
}

int64_t iris_adaptive_observation_count_impl(IrisAdaptiveState *state) {
  return state ? state->obs_count : 0;
}

double iris_adaptive_mean_error_impl(IrisAdaptiveState *state) {
  return state ? state->mean_err : 0.0;
}

void iris_adaptive_reset_stats_impl(IrisAdaptiveState *state) {
  if (!state)
    return;
  state->obs_count = 0;
  state->mean_err = 0.0;
  state->m2 = 0.0;
  state->max_err = 0.0;
  state->err_count = 0;
}

// ── Extern-compatible wrappers (int64_t handle) ───────────────────────────
/* A handle is a number that a program may keep after `adaptive_free`, so it is
 * looked up before it is used: an unknown one is no state. */
static IrisAdaptiveState *adaptive_states = NULL;
static pthread_mutex_t adaptive_states_mu = PTHREAD_MUTEX_INITIALIZER;

static IrisAdaptiveState *ad_h(int64_t h) {
  pthread_mutex_lock(&adaptive_states_mu);
  IrisAdaptiveState *state = adaptive_states;
  while (state && (int64_t)(intptr_t)state != h)
    state = state->next;
  pthread_mutex_unlock(&adaptive_states_mu);
  return state;
}

int64_t iris_adaptive_new(const char *name, int64_t n_params,
                          double learning_rate, double risk_threshold) {
  IrisAdaptiveState *state =
      iris_adaptive_new_impl(name, n_params, learning_rate, risk_threshold);
  pthread_mutex_lock(&adaptive_states_mu);
  state->next = adaptive_states;
  adaptive_states = state;
  pthread_mutex_unlock(&adaptive_states_mu);
  return (int64_t)(intptr_t)state;
}
int64_t iris_adaptive_free(int64_t handle) {
  pthread_mutex_lock(&adaptive_states_mu);
  IrisAdaptiveState **at = &adaptive_states;
  while (*at && (int64_t)(intptr_t)*at != handle)
    at = &(*at)->next;
  IrisAdaptiveState *state = *at;
  if (state)
    *at = state->next;
  pthread_mutex_unlock(&adaptive_states_mu);
  iris_adaptive_free_impl(state);
  return 0;
}
const char *iris_adaptive_name(int64_t handle) {
  IrisAdaptiveState *state = ad_h(handle);
  if (state && state->name)
    return xstrdup(state->name);
  return xstrdup("");
}
double iris_adaptive_get_param(int64_t handle, int64_t idx) {
  return iris_adaptive_get_param_impl(ad_h(handle), idx);
}
int64_t iris_adaptive_set_param(int64_t handle, int64_t idx, double value) {
  iris_adaptive_set_param_impl(ad_h(handle), idx, value);
  return 0;
}
int64_t iris_adaptive_n_params(int64_t handle) {
  return iris_adaptive_n_params_impl(ad_h(handle));
}
double iris_adaptive_learning_rate(int64_t handle) {
  return iris_adaptive_learning_rate_impl(ad_h(handle));
}
int64_t iris_adaptive_set_learning_rate(int64_t handle, double lr) {
  iris_adaptive_set_learning_rate_impl(ad_h(handle), lr);
  return 0;
}
int64_t iris_adaptive_record_error(int64_t handle, double error) {
  iris_adaptive_record_error_impl(ad_h(handle), error);
  return 0;
}
int iris_adaptive_is_unsafe(int64_t handle) {
  return iris_adaptive_is_unsafe_impl(ad_h(handle));
}
int64_t iris_adaptive_set_risk_threshold(int64_t handle, double threshold) {
  iris_adaptive_set_risk_threshold_impl(ad_h(handle), threshold);
  return 0;
}
int iris_adaptive_should_retrain(int64_t handle) {
  return iris_adaptive_should_retrain_impl(ad_h(handle));
}
int64_t iris_adaptive_set_retrain_threshold(int64_t handle, double threshold) {
  iris_adaptive_set_retrain_threshold_impl(ad_h(handle), threshold);
  return 0;
}
int64_t iris_adaptive_set_min_observations_for_retrain(int64_t handle,
                                                       int64_t n) {
  iris_adaptive_set_min_observations_for_retrain_impl(ad_h(handle), n);
  return 0;
}
int64_t iris_adaptive_adapt_threshold(int64_t handle, double observed_error) {
  iris_adaptive_adapt_threshold_impl(ad_h(handle), observed_error);
  return 0;
}
double iris_adaptive_current_threshold(int64_t handle) {
  return iris_adaptive_current_threshold_impl(ad_h(handle));
}
int64_t iris_adaptive_observation_count(int64_t handle) {
  return iris_adaptive_observation_count_impl(ad_h(handle));
}
double iris_adaptive_mean_error(int64_t handle) {
  return iris_adaptive_mean_error_impl(ad_h(handle));
}
/* The mean squared error, infinite until two errors are recorded: before that
 * nothing says how far a prediction may be off. */
double iris_adaptive_squared_error(int64_t handle) {
  IrisAdaptiveState *s = ad_h(handle);
  if (!s || s->obs_count < 2)
    return INFINITY;
  return s->m2 / (double)(s->obs_count - 1) + s->mean_err * s->mean_err;
}
/* Accessors for the metrics `adaptive_get_risk` claims to report. Without
 * these the stdlib had nothing real to read and substituted the mean for the
 * max and the observation count for the error count. See known-issues #34. */
double iris_adaptive_max_error(int64_t handle) {
  IrisAdaptiveState *s = ad_h(handle);
  return s ? s->max_err : 0.0;
}
int64_t iris_adaptive_error_count(int64_t handle) {
  IrisAdaptiveState *s = ad_h(handle);
  return s ? s->err_count : 0;
}
double iris_adaptive_last_risk(int64_t handle) {
  IrisAdaptiveState *s = ad_h(handle);
  if (!s)
    return 0.0;
  return iris_adaptive_get_risk_impl(s).last_risk;
}
double iris_adaptive_confidence(int64_t handle) {
  IrisAdaptiveState *s = ad_h(handle);
  if (!s)
    return 1.0;
  return iris_adaptive_get_risk_impl(s).confidence;
}
int64_t iris_adaptive_reset_stats(int64_t handle) {
  iris_adaptive_reset_stats_impl(ad_h(handle));
  return 0;
}
double iris_adaptive_uncertainty_bayes_update(int64_t handle, double prior_mean,
                                              double prior_var,
                                              double observation,
                                              double obs_var) {
  return iris_adaptive_uncertainty_bayes_update_impl(
      ad_h(handle), prior_mean, prior_var, observation, obs_var);
}

/* `iris_sandbox_check_ffi` is implemented in the unified sandbox section above.
 */

// ---------------------------------------------------------------------------
// Weak References, GC Stats, and Concurrency Timeouts
// ---------------------------------------------------------------------------

IrisWeakRef *iris_weak_ref_new(void *target) {
  IrisWeakRef *w = (IrisWeakRef *)xmalloc(sizeof(IrisWeakRef));
  w->target = target;
  w->next_weak = NULL;
  w->snapshot = NULL;
  if (!target || (uintptr_t)target <= (uintptr_t)0xFFFF) {
    w->target = NULL;
    return w;
  }
#if !defined(__wasm__)
  if (slab_any()) {
    IrisAllocHeader *shdr = slab_lookup_hdr(target);
    if (shdr) {
      object_lock(target);
      if (HDR_READ(shdr->tracked_rc) && iris_atom_load_i64(&shdr->rc) > 0) {
        w->next_weak = shdr->weak_refs;
        IRIS_SET_PTR(&shdr->weak_refs, w);
      } else {
        w->target = NULL;
      }
      object_unlock(target);
      return w;
    }
  }
#endif
  ensure_alloc_shards();
  IrisAllocShard *s = &alloc_shards[alloc_shard_idx(target)];
  shard_lock(s);
  if (shard_contains_locked(s, target)) {
    IrisAllocHeader *hdr = iris_hdr(target);
    if (hdr->tracked_rc && hdr->rc > 0) {
      w->next_weak = hdr->weak_refs;
      hdr->weak_refs = w;
    } else {
      w->target = NULL;
    }
  } else {
    w->target = NULL;
  }
  shard_unlock(s);
  return w;
}

IrisWeakRef *iris_weak_ref_snapshot(IrisVal *value) {
  iris_retain(value);
  IrisWeakRef *w = iris_weak_ref_new(value);
  w->snapshot = value;
  return w;
}

// Called after taking a strong reference under the target's allocator lock.
// Allocate wrappers only outside that lock. The option now owns the box.
static IrisOption *weak_upgrade_guarded(void *target, int32_t kind) {
  IrisVal *box;
  switch (kind) {
  case IRIS_RC_LIST: box = iris_box_list(target); break;
  case IRIS_RC_MAP: box = iris_box_map(target); break;
  case IRIS_RC_OPTION: box = iris_box_option(target); break;
  case IRIS_RC_RESULT: box = iris_box_result(target); break;
  default: box = (IrisVal *)target; break;
  }
  IrisOption *opt = iris_make_some(box);
  iris_release_kind(target, kind);
  return opt;
}

IrisOption *iris_weak_ref_upgrade(IrisWeakRef *w) {
  void *target = weak_target_load(w);
  if ((uintptr_t)target <= (uintptr_t)0xFFFF)
    return iris_make_none();
#if !defined(__wasm__)
  if (slab_any()) {
    IrisAllocHeader *shdr = slab_lookup_hdr(target);
    if (shdr) {
      /* While the lock is held, a target that is still set has not been given
       * back to the pool. Its last reference may be going, though. */
      object_lock(target);
      int held = weak_target_load(w) == target &&
                 HDR_READ(shdr->tracked_rc) && rc_add_if_any(shdr);
      int32_t kind = held ? HDR_READ(shdr->kind) : 0;
      if (held)
        HDR_SET(shdr->color, RC_COLOR_BLACK);
      object_unlock(target);
      return held ? weak_upgrade_guarded(target, kind) : iris_make_none();
    }
  }
#endif
  ensure_alloc_shards();
  IrisAllocShard *s = &alloc_shards[alloc_shard_idx(target)];
  shard_lock(s);
  if (shard_contains_locked(s, target)) {
    IrisAllocHeader *hdr = iris_hdr(target);
    if (weak_target_load(w) == target && hdr->tracked_rc && hdr->rc > 0) {
      hdr->rc++;
      hdr->color = RC_COLOR_BLACK;
      int32_t kind = hdr->kind;
      shard_unlock(s);
      return weak_upgrade_guarded(target, kind);
    }
  }
  shard_unlock(s);
  return iris_make_none();
}

int32_t iris_weak_ref_alive(IrisWeakRef *w) {
  void *target = weak_target_load(w);
  if ((uintptr_t)target <= (uintptr_t)0xFFFF)
    return 0;
#if !defined(__wasm__)
  if (slab_any()) {
    IrisAllocHeader *shdr = slab_lookup_hdr(target);
    if (shdr) {
      object_lock(target);
      int32_t alive = weak_target_load(w) == target &&
                      HDR_READ(shdr->tracked_rc) &&
                      iris_atom_load_i64(&shdr->rc) > 0;
      object_unlock(target);
      return alive;
    }
  }
#endif
  ensure_alloc_shards();
  IrisAllocShard *s = &alloc_shards[alloc_shard_idx(target)];
  shard_lock(s);
  int32_t alive = 0;
  if (shard_contains_locked(s, target)) {
    IrisAllocHeader *hdr = iris_hdr(target);
    alive = weak_target_load(w) == target && hdr->tracked_rc && hdr->rc > 0;
  }
  shard_unlock(s);
  return alive;
}

void iris_gc_stats(int64_t *out_alloc, int64_t *out_freed, int64_t *out_cycles,
                   int64_t *out_weak_inval) {
  mem_settle_counts();
  if (out_alloc)
    *out_alloc = iris_atom_load_i64(&gc_total_allocated);
  if (out_freed)
    *out_freed = iris_atom_load_i64(&gc_total_freed);
  if (out_cycles)
    *out_cycles = iris_atom_load_i64(&gc_cycles_collected);
  if (out_weak_inval)
    *out_weak_inval = iris_atom_load_i64(&gc_weak_refs_invalidated);
}

IrisOption *iris_chan_recv_timeout(IrisChannel *c, int64_t timeout_ms) {
  if (!c || timeout_ms <= 0)
    return iris_chan_try_recv(c);
  pthread_mutex_lock(&c->mu);
#if defined(__wasm__)
  /* Single-threaded: nothing can send while this waits, so an empty
   * channel stays empty for the whole timeout. */
  if (c->count == 0) {
    pthread_mutex_unlock(&c->mu);
    iris_sleep_ms(timeout_ms);
    return iris_make_none();
  }
#else
  if (c->count == 0) {
    struct timespec ts;
#if defined(_WIN32) || defined(_WIN64)
    SYSTEMTIME st;
    GetSystemTime(&st);
    FILETIME ft;
    SystemTimeToFileTime(&st, &ft);
    ULARGE_INTEGER uli;
    uli.LowPart = ft.dwLowDateTime;
    uli.HighPart = ft.dwHighDateTime;
    /* FILETIME is measured from 1601; pthread absolute timeouts use the
     * Unix epoch. Without this subtraction a millisecond timeout waits
     * roughly 369 years. */
    uint64_t unix_100ns = uli.QuadPart - 116444736000000000ULL;
    uint64_t ns_total = unix_100ns * 100 + (uint64_t)timeout_ms * 1000000;
    ts.tv_sec = (time_t)(ns_total / 1000000000);
    ts.tv_nsec = (long)(ns_total % 1000000000);
#else
    clock_gettime(CLOCK_REALTIME, &ts);
    int64_t ns = ts.tv_nsec + (timeout_ms % 1000) * 1000000;
    ts.tv_sec += (timeout_ms / 1000) + (ns / 1000000000);
    ts.tv_nsec = ns % 1000000000;
#endif
    while (c->count == 0) {
      int res = pthread_cond_timedwait(&c->not_empty, &c->mu, &ts);
      if (res != 0)
        break;
    }
  }
#endif
  if (c->count == 0) {
    pthread_mutex_unlock(&c->mu);
    return iris_make_none();
  }
  IrisVal *val = c->buf[c->head];
  c->head = (c->head + 1) % c->cap;
  c->count--;
  if (c->max_cap >= 0)
    pthread_cond_signal(&c->not_full);
  pthread_mutex_unlock(&c->mu);
  IrisOption *opt = iris_make_some(val);
  if (val)
    iris_release(val);
  return opt;
}

int32_t iris_task_group_join_timeout(IrisTaskGroup *tg, int64_t timeout_ms) {
  (void)timeout_ms;
  if (!tg)
    return 1;
  iris_task_group_join(tg);
  return 1;
}

// ---------------------------------------------------------------------------
// New builtins (called via generic BuiltinCall codegen path)
// ---------------------------------------------------------------------------

int64_t iris_list_remove(IrisList *l, int64_t idx) {
  if (idx < 0 || (size_t)idx >= l->len) {
    iris_runtime_error("E0403",
                       "index %" PRId64 " is out of bounds for length %zu",
                       (int64_t)idx, l->len);
    iris_fatal();
  }
  iris_tx_record_list(l);
  if (l->elem_kind) {
    IrisVal spare;
    int64_t gone = list_at(l, (size_t)idx, &spare)->i64;
    size_t size = list_number_size(l->elem_kind);
    char *place = (char *)l->raw_data + (size_t)idx * size;
    memmove(place, place + size, (l->len - (size_t)idx - 1) * size);
    l->len--;
    return gone;
  }
  IrisVal *removed = l->data[idx];
  int64_t out = removed ? removed->i64 : 0;
  for (size_t j = (size_t)idx; j + 1 < l->len; j++)
    l->data[j] = l->data[j + 1];
  l->len--;
  if (removed && !iris_list_is_chunk_ptr(l, removed))
    iris_release(removed);
  return out;
}

int64_t iris_list_insert(IrisList *l, int64_t idx, IrisVal *val) {
  if (idx < 0 || (size_t)idx > l->len) {
    iris_runtime_error("E0403",
                       "index %" PRId64 " is out of bounds for length %zu",
                       (int64_t)idx, l->len);
    iris_fatal();
  }
  iris_list_ensure_boxed(l);
  iris_tx_record_list(l);
  if (l->len == l->cap) {
    l->cap = l->cap ? l->cap * 2 : 8;
    l->data = xrealloc(l->data, sizeof(IrisVal *) * l->cap);
  }
  for (size_t j = l->len; j > (size_t)idx; j--)
    l->data[j] = l->data[j - 1];
  if (iris_needs_arena_copy(val)) {
    IrisVal *slot = iris_list_arena_slot(l);
    *slot = *val;
    slot->vflags = IRIS_VFLAG_ARENA;
    val = slot;
  } else if (val) {
    iris_retain(val);
  }
  l->data[idx] = val;
  l->len++;
  return 0;
}

IrisVal *iris_map_entries(IrisVal *map_val) {
  IrisMap *m = iris_unbox_map(map_val);
  IrisList *entries = iris_list_new();
  size_t n;
  IrisMapEntry **sorted = map_sorted_entries(m, &n);
  for (size_t i = 0; i < n; i++) {
    IrisVal *key = iris_box_str(sorted[i]->key);
    IrisVal *pair = iris_make_struct(2, key, iris_map_entry_val(sorted[i]));
    iris_list_push(entries, pair);
  }
  free(sorted);
  return iris_box_list(entries);
}

IrisVal *iris_recv_timeout(IrisChannel *chan, int64_t timeout_ms) {
  IrisOption *opt = iris_chan_recv_timeout(chan, timeout_ms);
  return (IrisVal *)opt;
}

void iris_chan_send_b(IrisVal *chan_val, IrisVal *val) {
  IrisChannel *c = iris_unbox_chan(chan_val);
  iris_chan_send(c, val);
}

IrisWeakRef *iris_weak_ref(IrisVal *val) { return iris_weak_ref_new(val); }

int32_t iris_weak_alive(IrisWeakRef *w) { return iris_weak_ref_alive(w); }

IrisVal *iris_weak_upgrade(IrisWeakRef *w) {
  IrisOption *opt = iris_weak_ref_upgrade(w);
  return (IrisVal *)opt;
}

/* The map itself, not a box: generated code holds a `map<K, V>` as a raw
 * IrisMap*, so a boxed return made `map_len(gc_stats())` read the box as a
 * map and answer 0. */
IrisMap *iris_gc_stats_map(void) {
  int64_t alloc = 0, freed = 0, cycles = 0, weak_inv = 0;
  iris_gc_stats(&alloc, &freed, &cycles, &weak_inv);
  IrisMap *m = iris_map_new();
  iris_map_set_str(m, "allocated", iris_box_i64(alloc));
  iris_map_set_str(m, "freed", iris_box_i64(freed));
  iris_map_set_str(m, "cycles", iris_box_i64(cycles));
  iris_map_set_str(m, "weak_invalidated", iris_box_i64(weak_inv));
  // Long-form aliases used by older interpreter-only programs.
  iris_map_set_str(m, "cycles_collected", iris_box_i64(cycles));
  iris_map_set_str(m, "weak_refs_invalidated", iris_box_i64(weak_inv));

  mem_settle_counts();
  int64_t raw_allocs = iris_atom_load_i64(&g_raw_allocs);
  int64_t raw_frees = iris_atom_load_i64(&g_raw_frees);
  int64_t raw_live = iris_atom_load_i64(&g_raw_bytes_live) + node_bytes_live();
  int64_t raw_peak = iris_atom_load_i64(&g_raw_bytes_peak);
  int64_t rc_live = iris_atom_load_i64(&gc_rc_live);
  int64_t tasks_live = iris_atom_load_i64(&g_tasks_live);
  iris_map_set_str(m, "raw_allocs", iris_box_i64(raw_allocs));
  iris_map_set_str(m, "raw_frees", iris_box_i64(raw_frees));
  iris_map_set_str(m, "raw_bytes_live", iris_box_i64(raw_live));
  iris_map_set_str(m, "raw_bytes_peak", iris_box_i64(raw_peak));
  iris_map_set_str(m, "rc_live", iris_box_i64(rc_live));
  iris_map_set_str(m, "tasks_live", iris_box_i64(tasks_live));

  IrisUiPool *ap = iris_active_ui_pool;
  int64_t pool_live = 0;
  int64_t pool_peak = 0;
  if (ap) {
    pthread_mutex_lock(&ap->mu);
    pool_live = ap->bytes_live;
    pool_peak = ap->bytes_peak;
    pthread_mutex_unlock(&ap->mu);
  }
  iris_map_set_str(m, "pool_bytes_live", iris_box_i64(pool_live));
  iris_map_set_str(m, "pool_bytes_peak", iris_box_i64(pool_peak));

  /* Per-site keys are opt-in: they vary with the program's allocation sites,
   * while gc_stats() is also used as a stable cross-backend diagnostic. */
  if (getenv("IRIS_ALLOC_SITE_STATS")) {
    pthread_mutex_lock(&alloc_sites_mu);
    for (int i = 0; i < ALLOC_SITE_SLOTS; i++) {
      if (alloc_sites[i].count <= 0)
        continue;
      char key[48];
      snprintf(key, sizeof(key), "site:%lld", (long long)alloc_sites[i].site);
      iris_map_set_str(m, key, iris_box_i64(alloc_sites[i].count));
    }
    pthread_mutex_unlock(&alloc_sites_mu);
  }
  return m;
}

int32_t iris_gc_collect_call(void) {
  iris_gc_collect();
  return 1; /* IRIS gc_collect() returns bool, true on completion. */
}

/* ------------------------------------------------------------------------- */
/* Dynamic reflection                                                       */
/* ------------------------------------------------------------------------- */

/* Full source reflection is implemented by the Rust IR interpreter, which
 * owns the parser, borrow checker, effect checker and IR verifier. A native
 * program currently links only this compact C runtime, not the compiler.
 *
 * The previous native implementation guessed at one integer operator or
 * concatenated every quoted substring, returned Ok for invalid programs, and
 * therefore made reflect_validate execute unvalidated input while claiming it
 * had been type checked. An explicit capability failure is safe and honest;
 * silently evaluating a different language is not. */
int32_t iris_reflection_available(void) { return 0; }

int32_t iris_validate(const char *source) {
  (void)source;
  return 0;
}

static IrisResult *iris_reflection_unavailable(void) {
  return iris_make_err(
      iris_box_str("source reflection is unavailable in standalone native "
                   "binaries; run with IRIS_FORCE_INTERP=1"));
}

IrisResult *iris_eval(const char *source) {
  (void)source;
  return iris_reflection_unavailable();
}

IrisResult *iris_eval_i64(const char *source) {
  (void)source;
  return iris_reflection_unavailable();
}

IrisResult *iris_meta_analyze(const char *source) {
  (void)source;
  return iris_reflection_unavailable();
}

IrisResult *iris_reflect_compute(const char *source, int64_t max_steps) {
  (void)source;
  (void)max_steps;
  return iris_reflection_unavailable();
}

IrisResult *iris_meta_emit_ir(const char *source) {
  (void)source;
  return iris_reflection_unavailable();
}

IrisResult *iris_meta_apply_edit(const char *source, int64_t start_byte,
                                 int64_t end_byte, const char *replacement) {
  (void)source;
  (void)start_byte;
  (void)end_byte;
  (void)replacement;
  return iris_reflection_unavailable();
}

/* ===========================================================================
 * Cooperative task executor: the native half of `async def` / `await`.
 *
 * Mirrors src/interp/async_exec.rs. `async def f` compiles to a constructor
 * that creates a task and schedules it, plus a poll function that runs the
 * body until it completes or reaches an `await` on an unfinished task (the
 * state-machine transformation in src/pass/async_lower.rs). Values that live
 * across an `await` are kept in the task's frame. A slot either owns a boxed
 * value (a constructor argument or a result; dropped when overwritten or when
 * the task completes), holds a raw pointer whose lifetime is managed by the
 * program's own retain/release, or owns a raw spill buffer holding a value's
 * bits exactly as a register would.
 *
 * The executor is per thread: a task belongs to the thread that created it.
 * Tasks are not freed, since their results may still be read through a handle.
 * ===========================================================================
 */

typedef struct IrisTask IrisTask;
typedef int64_t (*IrisPollFn)(IrisTask *);

enum {
  IRIS_TASK_POLL = 0,
  IRIS_TASK_SLEEP = 1,
  IRIS_TASK_RECV = 2,
  IRIS_TASK_YIELD = 3,
  /* Completes with the index of the first of its inputs to finish. */
  IRIS_TASK_ANY = 4,
  /* Completes when a socket can be read without blocking (data, a pending
   * connection on a listener, end of stream, or an error). */
  IRIS_TASK_READABLE = 5,
  /* Completes when a socket can be written without blocking. */
  IRIS_TASK_WRITABLE = 6,
};

enum {
  IRIS_SLOT_BORROWED = 0,
  IRIS_SLOT_BOXED = 1,
  IRIS_SLOT_RAW = 2,
};

typedef struct {
  void *value;
  int32_t owned;
} IrisTaskSlot;

/* A task is freed when its reference count reaches zero. References: the
 * program's handle (taken at creation; dropped by iris_async_release, which
 * the compiler emits once a task it created has been awaited or handed to
 * async_any and is used nowhere else), plus one while it is queued, one per
 * waiters-list entry, one while it is a pending timer or receive, and one per
 * any-task it is an input of. A handle the program keeps elsewhere (a list, a
 * record, a second await) is never released, so that task is never freed. */
struct IrisTask {
  IrisPollFn poll;
  IrisTaskSlot *slots;
  int64_t nslots;
  int64_t state;
  int done;
  int scheduled;
  void *result;
  int32_t result_owned;
  IrisTask **waiters;
  int64_t nwaiters;
  int64_t capwaiters;
  int kind;
  int cancelled;
  int64_t deadline_ms;
  int64_t sock;
  IrisChannel *chan;
  IrisTask **inputs;
  int64_t ninputs;
  int64_t capinputs;
  int64_t refs;
  IrisTask *next;
  /* While it is not running: the handlers in force where it was created, and
   * those it has installed. NULL when there are none: it then runs with those
   * of whoever runs it. */
  IrisHandlerFrame *handlers;
};

static IRIS_THREAD_LOCAL IrisTask *iris_exec_head = NULL;
static int thread_has_tasks(void) {
  return iris_exec_head != NULL || iris_current_task_group != NULL;
}
static IRIS_THREAD_LOCAL IrisTask *iris_exec_tail = NULL;
static IRIS_THREAD_LOCAL IrisTask **iris_exec_leaves = NULL;
static IRIS_THREAD_LOCAL int64_t iris_exec_nleaves = 0;
static IRIS_THREAD_LOCAL int64_t iris_exec_capleaves = 0;

static int64_t iris_monotonic_ms(void) {
#ifdef _WIN32
  /* GetTickCount64 advances in ~16 ms steps; timers need millisecond order. */
  static LARGE_INTEGER frequency;
  LARGE_INTEGER now;
  if (frequency.QuadPart == 0)
    QueryPerformanceFrequency(&frequency);
  QueryPerformanceCounter(&now);
  int64_t per_ms = (int64_t)(frequency.QuadPart / 1000);
  return (int64_t)now.QuadPart / (per_ms > 0 ? per_ms : 1);
#else
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return (int64_t)ts.tv_sec * 1000 + (int64_t)(ts.tv_nsec / 1000000);
#endif
}

static IrisTask *iris_task_alloc(IrisPollFn poll, int kind) {
  IrisTask *t = (IrisTask *)calloc(1, sizeof(IrisTask));
  if (!t) {
    iris_panic("out of memory creating a task");
    return NULL;
  }
  t->poll = poll;
  t->kind = kind;
  if (kind == IRIS_TASK_POLL) {
    t->handlers = iris_handlers;
    iris_handlers_keep(t->handlers);
  }
  t->refs = 1; /* the program's handle */
  iris_atom_add_i64(&g_tasks_live, 1);
  return t;
}

void *iris_async_task_new(void *poll) {
  return iris_task_alloc((IrisPollFn)poll, IRIS_TASK_POLL);
}

static void iris_task_slot_clear(IrisTaskSlot *slot) {
  if (slot->value) {
    if (slot->owned == IRIS_SLOT_BOXED)
      iris_drop_box((IrisVal *)slot->value);
    else if (slot->owned == IRIS_SLOT_RAW)
      free(slot->value);
  }
  slot->value = NULL;
  slot->owned = IRIS_SLOT_BORROWED;
}

static void iris_task_ref(IrisTask *t) {
  if (t)
    iris_atom_add_i64(&t->refs, 1);
}

static void iris_task_unref(IrisTask *t);

/* Drop a task's frame, waiter and input references. Leaves `t` itself. */
static void iris_task_drop_contents(IrisTask *t) {
  if (t->chan) {
    /* Completion, cancellation and final unref share this cleanup. */
    IrisChannel *chan = t->chan;
    t->chan = NULL;
    int64_t pool = iris_async_pause_pool();
    iris_release_kind(chan, IRIS_RC_CHAN);
    iris_async_resume_pool(pool);
  }
  for (int64_t i = 0; i < t->nslots; i++)
    iris_task_slot_clear(&t->slots[i]);
  free(t->slots);
  t->slots = NULL;
  t->nslots = 0;
  IrisTask **inputs = t->inputs;
  int64_t ninputs = t->ninputs;
  t->inputs = NULL;
  t->ninputs = 0;
  t->capinputs = 0;
  for (int64_t i = 0; i < ninputs; i++)
    iris_task_unref(inputs[i]);
  free(inputs);
}

static void iris_task_unref(IrisTask *t) {
  if (!t || (iris_atom_add_i64(&t->refs, -1) - 1) > 0)
    return;
  iris_task_drop_contents(t);
  IrisTask **waiters = t->waiters;
  int64_t nwaiters = t->nwaiters;
  t->waiters = NULL;
  t->nwaiters = 0;
  for (int64_t i = 0; i < nwaiters; i++)
    iris_task_unref(waiters[i]);
  free(waiters);
  if (t->result_owned && t->result)
    iris_drop_box((IrisVal *)t->result);
  iris_handlers_drop(t->handlers);
  iris_atom_add_i64(&g_tasks_live, -1);
  free(t);
}

/* The program no longer uses this handle (emitted by the compiler). */
void iris_async_release(void *task) { iris_task_unref((IrisTask *)task); }

/* Grow the frame so `slot` exists. Returns 0 on failure. */
static int iris_task_reserve(IrisTask *t, int64_t slot) {
  if (slot < t->nslots)
    return 1;
  int64_t n = t->nslots ? t->nslots * 2 : 8;
  while (n <= slot)
    n *= 2;
  IrisTaskSlot *grown =
      (IrisTaskSlot *)realloc(t->slots, (size_t)n * sizeof(IrisTaskSlot));
  if (!grown) {
    iris_panic("out of memory growing a task frame");
    return 0;
  }
  memset(grown + t->nslots, 0, (size_t)(n - t->nslots) * sizeof(IrisTaskSlot));
  t->slots = grown;
  t->nslots = n;
  return 1;
}

void iris_async_frame_set(void *task, int64_t slot, void *value,
                          int32_t owned) {
  IrisTask *t = (IrisTask *)task;
  if (!t || slot < 0 || !iris_task_reserve(t, slot))
    return;
  iris_task_slot_clear(&t->slots[slot]);
  t->slots[slot].value = value;
  t->slots[slot].owned = owned ? IRIS_SLOT_BOXED : IRIS_SLOT_BORROWED;
}

/* The buffer of a raw spill slot, at least `size` bytes; the caller stores the
 * value's bits in it. The slot owns only the buffer, never what it points to.
 */
void *iris_async_spill_slot(void *task, int64_t slot, int64_t size) {
  IrisTask *t = (IrisTask *)task;
  if (!t || slot < 0 || !iris_task_reserve(t, slot))
    return NULL;
  IrisTaskSlot *s = &t->slots[slot];
  if (s->owned != IRIS_SLOT_RAW || !s->value) {
    iris_task_slot_clear(s);
    s->value = calloc(1, (size_t)(size > 16 ? size : 16));
    if (!s->value) {
      iris_panic("out of memory keeping a value across an await");
      return NULL;
    }
    s->owned = IRIS_SLOT_RAW;
  }
  return s->value;
}

void *iris_async_reload_slot(void *task, int64_t slot) {
  IrisTask *t = (IrisTask *)task;
  if (!t || slot < 0 || slot >= t->nslots ||
      t->slots[slot].owned != IRIS_SLOT_RAW) {
    iris_panic("internal error: async spill slot read before it was written");
    return NULL;
  }
  return t->slots[slot].value;
}

void *iris_async_frame_get(void *task, int64_t slot) {
  IrisTask *t = (IrisTask *)task;
  if (!t || slot < 0 || slot >= t->nslots) {
    iris_panic("internal error: async frame slot read before it was written");
    return NULL;
  }
  return t->slots[slot].value;
}

int64_t iris_async_state(void *task) {
  return task ? ((IrisTask *)task)->state : 0;
}

void iris_async_set_state(void *task, int64_t state) {
  if (task)
    ((IrisTask *)task)->state = state;
}

void iris_async_schedule(void *task) {
  IrisTask *t = (IrisTask *)task;
  if (!t || t->done || t->scheduled)
    return;
  t->scheduled = 1;
  iris_task_ref(t); /* the queue's */
  t->next = NULL;
  if (iris_exec_tail)
    iris_exec_tail->next = t;
  else
    iris_exec_head = t;
  iris_exec_tail = t;
}

int32_t iris_async_is_done(void *task) {
  return task && ((IrisTask *)task)->done ? 1 : 0;
}

void iris_async_wait(void *task, void *target) {
  IrisTask *t = (IrisTask *)target;
  if (!t || t->done) {
    iris_async_schedule(task);
    return;
  }
  if (t->nwaiters == t->capwaiters) {
    int64_t n = t->capwaiters ? t->capwaiters * 2 : 4;
    IrisTask **grown =
        (IrisTask **)realloc(t->waiters, (size_t)n * sizeof(IrisTask *));
    if (!grown) {
      iris_panic("out of memory registering a task waiter");
      return;
    }
    t->waiters = grown;
    t->capwaiters = n;
  }
  iris_task_ref((IrisTask *)task); /* the waiters list's */
  t->waiters[t->nwaiters++] = (IrisTask *)task;
}

/* Finish `t` (with a result, or cancelled): drop its frame and wake every
 * task waiting on it. */
static void iris_task_finish(IrisTask *t, void *value, int32_t owned,
                             int cancelled) {
  if (!t || t->done)
    return;
  t->done = 1;
  t->cancelled = cancelled;
  t->result = value;
  t->result_owned = owned;
  iris_task_drop_contents(t);
  IrisTask **waiters = t->waiters;
  int64_t nwaiters = t->nwaiters;
  t->waiters = NULL;
  t->nwaiters = 0;
  t->capwaiters = 0;
  for (int64_t i = 0; i < nwaiters; i++) {
    iris_async_schedule(waiters[i]); /* takes the queue's reference first */
    iris_task_unref(waiters[i]);
  }
  free(waiters);
}

void iris_async_complete(void *task, void *value, int32_t owned) {
  iris_task_finish((IrisTask *)task, value, owned, 0);
}

/* Stop a task: it is never polled again, a timer or receive it stands for is
 * dropped (a cancelled receive takes no value), and whatever awaits it wakes;
 * awaiting a cancelled task is an error. */
void iris_async_cancel(void *task) {
  IrisTask *t = (IrisTask *)task;
  if (!t || t->done)
    return;
  iris_task_finish(t, NULL, 0, 1);

  // There may never be another executor tick. Release this thread's queue
  // reference now, without polling unrelated tasks or waking them early.
  if (t->scheduled) {
    IrisTask *prev = NULL;
    for (IrisTask *it = iris_exec_head; it; it = it->next) {
      if (it == t) {
        if (prev)
          prev->next = t->next;
        else
          iris_exec_head = t->next;
        if (iris_exec_tail == t)
          iris_exec_tail = prev;
        t->scheduled = 0;
        t->next = NULL;
        iris_task_unref(t);
        return;
      }
      prev = it;
    }
  }
  for (int64_t i = 0; i < iris_exec_nleaves; ++i) {
    if (iris_exec_leaves[i] == t) {
      --iris_exec_nleaves;
      memmove(&iris_exec_leaves[i], &iris_exec_leaves[i + 1],
              (size_t)(iris_exec_nleaves - i) * sizeof(*iris_exec_leaves));
      iris_task_unref(t);
      return;
    }
  }
}

int32_t iris_async_is_cancelled(void *task) {
  return task && ((IrisTask *)task)->cancelled ? 1 : 0;
}

void *iris_async_result(void *task) {
  IrisTask *t = (IrisTask *)task;
  if (!t || !t->done) {
    iris_panic("internal error: result of an unfinished task was read");
    return NULL;
  }
  if (t->cancelled) {
    iris_panic("awaited a task that was cancelled");
    return NULL;
  }
  return t->result;
}

/* `async_any(...)`: a task that completes with the index of the first input
 * to finish. Inputs are added one by one; each registers it as a waiter. */
void *iris_async_any_new(void) { return iris_task_alloc(NULL, IRIS_TASK_ANY); }

void iris_async_any_add(void *any, void *input) {
  IrisTask *a = (IrisTask *)any;
  if (!a || !input || a->done)
    return;
  if (a->ninputs == a->capinputs) {
    int64_t n = a->capinputs ? a->capinputs * 2 : 4;
    IrisTask **grown =
        (IrisTask **)realloc(a->inputs, (size_t)n * sizeof(IrisTask *));
    if (!grown) {
      iris_panic("out of memory waiting for several tasks");
      return;
    }
    a->inputs = grown;
    a->capinputs = n;
  }
  iris_task_ref((IrisTask *)input); /* the any-task's */
  a->inputs[a->ninputs++] = (IrisTask *)input;
  /* Schedules `a` right away when the input has already finished. */
  iris_async_wait(a, input);
}

void *iris_async_any_list(IrisList *tasks) {
  void *any = iris_async_any_new();
  int64_t n = tasks ? iris_list_len(tasks) : 0;
  for (int64_t i = 0; i < n; i++) {
    iris_async_any_add(any, iris_unbox_task(iris_list_get(tasks, i)));
  }
  return any;
}

static int iris_task_is_leaf(IrisTask *t) {
  return t->kind == IRIS_TASK_SLEEP || t->kind == IRIS_TASK_RECV ||
         t->kind == IRIS_TASK_YIELD || t->kind == IRIS_TASK_READABLE ||
         t->kind == IRIS_TASK_WRITABLE;
}

/* Complete an any-task once an input has finished, cancelling the losing
 * timers and receives so that a losing receive never takes a value. Other
 * losing tasks keep running: their handles may still be awaited. */
static void iris_exec_finish_any(IrisTask *a) {
  int64_t winner = -1;
  for (int64_t i = 0; i < a->ninputs; i++) {
    if (a->inputs[i]->done) {
      winner = i;
      break;
    }
  }
  if (winner < 0)
    return;
  for (int64_t i = 0; i < a->ninputs; i++) {
    IrisTask *input = a->inputs[i];
    if (i != winner && !input->done && iris_task_is_leaf(input))
      iris_async_cancel(input);
  }
  iris_async_complete(a, iris_box_i64(winner), 1);
}

static void iris_exec_add_leaf(IrisTask *t) {
  if (iris_exec_nleaves == iris_exec_capleaves) {
    int64_t n = iris_exec_capleaves ? iris_exec_capleaves * 2 : 16;
    IrisTask **grown =
        (IrisTask **)realloc(iris_exec_leaves, (size_t)n * sizeof(IrisTask *));
    if (!grown) {
      iris_panic("out of memory registering a timer or receive");
      return;
    }
    iris_exec_leaves = grown;
    iris_exec_capleaves = n;
  }
  iris_task_ref(t); /* the leaves list's */
  iris_exec_leaves[iris_exec_nleaves++] = t;
}

void *iris_async_sleep(int64_t ms) {
  IrisTask *t = iris_task_alloc(NULL, IRIS_TASK_SLEEP);
  t->deadline_ms = iris_monotonic_ms() + (ms > 0 ? ms : 0);
  iris_exec_add_leaf(t);
  return t;
}

void *iris_async_recv(void *chan) {
  IrisTask *t = iris_task_alloc(NULL, IRIS_TASK_RECV);
  /* Both sender and caller may release the channel before the executor
   * polls this leaf. Its reference belongs to the task, outside the pool. */
  int64_t pool = iris_async_pause_pool();
  iris_retain_kind(chan, IRIS_RC_CHAN);
  iris_async_resume_pool(pool);
  t->chan = (IrisChannel *)chan;
  iris_exec_add_leaf(t);
  return t;
}

/* `tcp_connect_async` and the like: a worker makes the call that blocks and
 * sends its result to the channel the task receives from, so other tasks run
 * meanwhile. */
typedef struct {
  IrisVal *(*call)(const char *text, const char *data, int64_t number);
  char *text;
  char *data;
  int64_t number;
  IrisChannel *result;
} IrisIoCall;

static void *iris_io_worker(void *arg) {
  IrisIoCall *io = (IrisIoCall *)arg;
  IrisVal *value = io->call(io->text, io->data, io->number);
  iris_chan_send(io->result, value);
  iris_release_kind(io->result, IRIS_RC_CHAN);
  free(io->text);
  free(io->data);
  free(io);
  return NULL;
}

static void *iris_io_task(IrisVal *(*call)(const char *, const char *, int64_t),
                          const char *text, const char *data, int64_t number) {
  IrisIoCall *io = (IrisIoCall *)calloc(1, sizeof(IrisIoCall));
  if (!io) {
    fprintf(stderr, "iris: out of memory\n");
    iris_fatal();
  }
  io->call = call;
  io->text = strdup(text ? text : "");
  io->data = strdup(data ? data : "");
  io->number = number;
  int64_t pool = iris_async_pause_pool();
  io->result = iris_chan_new(1);
  iris_retain_kind(io->result, IRIS_RC_CHAN);
  iris_async_resume_pool(pool);
  void *task = iris_async_recv(io->result);
  iris_spawn_fn((void *)iris_io_worker, io);
  return task;
}

static IrisVal *iris_io_connect(const char *host, const char *data,
                                int64_t port) {
  (void)data;
  return iris_box_i64(iris_tcp_connect(host, port));
}

static IrisVal *iris_io_write(const char *text, const char *data,
                              int64_t conn) {
  (void)text;
  iris_tcp_write(conn, data);
  return iris_box_i64(0);
}

static IrisVal *iris_io_get(const char *url, const char *data, int64_t number) {
  (void)data;
  (void)number;
  return box_owned_str(iris_http_get(url));
}

void *iris_tcp_connect_async(const char *host, int64_t port) {
  iris_sandbox_require_network(host);
  return iris_io_task(iris_io_connect, host, NULL, port);
}

void *iris_tcp_write_async(int64_t conn, const char *data) {
  iris_sandbox_require_network_enabled();
  return iris_io_task(iris_io_write, NULL, data, conn);
}

void *iris_http_get_async(const char *url) {
  iris_sandbox_require_url_network(url);
  return iris_io_task(iris_io_get, url, NULL, 0);
}

void *iris_async_yield(void) {
  IrisTask *t = iris_task_alloc(NULL, IRIS_TASK_YIELD);
  iris_exec_add_leaf(t);
  return t;
}

/* A task that completes when `sock` (a socket handle from tcp_listen,
 * tcp_accept or tcp_connect) can be read without blocking: awaiting it lets
 * other tasks run while a connection or data is on its way. */
void *iris_async_readable(int64_t sock) {
  iris_sandbox_require_network_enabled();
  IrisTask *t = iris_task_alloc(NULL, IRIS_TASK_READABLE);
  t->sock = sock;
  iris_exec_add_leaf(t);
  return t;
}

/* A task that completes when `sock` can be written without blocking. */
void *iris_async_writable(int64_t sock) {
  iris_sandbox_require_network_enabled();
  IrisTask *t = iris_task_alloc(NULL, IRIS_TASK_WRITABLE);
  t->sock = sock;
  iris_exec_add_leaf(t);
  return t;
}

#if defined(__IRIS_WASM_STUB)
/* No sockets: a readable/writable task completes at once. */
static int iris_sockets_poll_events(const int64_t *socks, const int *writable,
                                    int *ready, int64_t n, int64_t timeout_ms) {
  (void)timeout_ms;
  (void)writable;
  for (int64_t i = 0; i < n; i++)
    ready[i] = 1;
  (void)socks;
  return (int)n;
}
#else
/* Poll `n` sockets for readability or writability for up to `timeout_ms` (0:
 * just check); sets ready[i] and returns how many are ready. Hang-ups and
 * errors count as ready, so the I/O that follows reports them. */
static int iris_sockets_poll_events(const int64_t *socks, const int *writable,
                                    int *ready, int64_t n, int64_t timeout_ms) {
  if (n <= 0)
    return 0;
  int64_t wake_fd = (timeout_ms > 0) ? iris_async_wakeup_fd() : -1;
  int64_t total = n + (wake_fd >= 0 ? 1 : 0);
#ifdef _WIN32
  WSAPOLLFD *fds = (WSAPOLLFD *)calloc((size_t)total, sizeof(WSAPOLLFD));
#else
  struct pollfd *fds =
      (struct pollfd *)calloc((size_t)total, sizeof(struct pollfd));
#endif
  if (!fds) {
    iris_panic("out of memory polling sockets");
    return 0;
  }
  for (int64_t i = 0; i < n; i++) {
    int want_write = writable && writable[i];
#ifdef _WIN32
    fds[i].fd = (SOCKET)socks[i];
    fds[i].events = want_write ? POLLWRNORM : POLLRDNORM;
#else
    fds[i].fd = (int)socks[i];
    fds[i].events = want_write ? POLLOUT : POLLIN;
#endif
    ready[i] = 0;
  }
  if (wake_fd >= 0) {
#ifdef _WIN32
    fds[n].fd = (SOCKET)wake_fd;
    fds[n].events = POLLRDNORM;
#else
    fds[n].fd = (int)wake_fd;
    fds[n].events = POLLIN;
#endif
  }
  int timeout = timeout_ms > 0x7fffffff ? 0x7fffffff : (int)timeout_ms;
#ifdef _WIN32
  int got = iris_load_ws2() ? p_WSAPoll(fds, (ULONG)total, timeout) : -1;
#else
  int got = poll(fds, (nfds_t)total, timeout);
#endif
  if (wake_fd >= 0 && got > 0 && fds[n].revents != 0) {
    iris_async_wakeup_drain();
  }
  int count = 0;
  for (int64_t i = 0; i < n; i++) {
    /* A failed poll marks everything ready: the I/O reports the error. */
    if (got < 0 || fds[i].revents != 0) {
      ready[i] = 1;
      count++;
    }
  }
  free(fds);
  return count;
}
#endif

static int iris_sockets_poll(const int64_t *socks, int *ready, int64_t n,
                             int64_t timeout_ms) {
  return iris_sockets_poll_events(socks, NULL, ready, n, timeout_ms);
}

/* How long an executor waiting on sockets polls them before re-checking its
 * other leaves: a channel send does not interrupt the poll. */
#define IRIS_EXEC_SOCKET_RECHECK_MS 50

static int iris_exec_wait_sockets(int64_t wait_ms) {
  int64_t n = 0;
  for (int64_t i = 0; i < iris_exec_nleaves; i++) {
    IrisTask *t = iris_exec_leaves[i];
    if ((t->kind == IRIS_TASK_READABLE || t->kind == IRIS_TASK_WRITABLE) &&
        !t->done)
      n++;
  }
  if (n == 0)
    return 0;
  int64_t *socks = (int64_t *)malloc((size_t)n * sizeof(int64_t));
  int *writable = (int *)malloc((size_t)n * sizeof(int));
  int *ready = (int *)malloc((size_t)n * sizeof(int));
  if (!socks || !writable || !ready) {
    iris_panic("out of memory polling sockets");
    return 0;
  }
  int64_t k = 0;
  for (int64_t i = 0; i < iris_exec_nleaves; i++) {
    IrisTask *t = iris_exec_leaves[i];
    if ((t->kind == IRIS_TASK_READABLE || t->kind == IRIS_TASK_WRITABLE) &&
        !t->done) {
      socks[k] = t->sock;
      writable[k] = (t->kind == IRIS_TASK_WRITABLE);
      k++;
    }
  }
  iris_sockets_poll_events(socks, writable, ready, n, wait_ms);
  free(socks);
  free(writable);
  free(ready);
  return 1;
}

/* How long an executor waiting only on receives sleeps before re-checking
 * them, in case a value arrives without a wake-up. */
#define IRIS_EXEC_RECV_RECHECK_MS 50

/* Complete every leaf whose condition holds. Returns whether any did; sets
 * *wait_ms to how long the executor may sleep (-1: there are no leaves). */
static int iris_exec_tick_leaves(int after_idle, int64_t *wait_ms) {
  int64_t wait = -1;
  int64_t now = iris_monotonic_ms();
  int64_t keep = 0;
  int64_t count = iris_exec_nleaves;
  *wait_ms = -1;
  if (count == 0)
    return 0;
  /* Leaves that finish this tick, completed below in the order they became
   * ready, so timers that expire between two ticks keep deadline order;
   * and cancelled leaves, released below. */
  IrisTask **done = (IrisTask **)malloc((size_t)count * sizeof(IrisTask *));
  void **values = (void **)malloc((size_t)count * sizeof(void *));
  int64_t *ready_at = (int64_t *)malloc((size_t)count * sizeof(int64_t));
  IrisTask **dropped = (IrisTask **)malloc((size_t)count * sizeof(IrisTask *));
  int64_t ndone = 0;
  int64_t ndropped = 0;
  if (!done || !values || !ready_at || !dropped) {
    iris_panic("out of memory running timers");
    return 0;
  }
  int64_t sleep_cutoff = now;
  for (int64_t i = 0; i < count; i++) {
    IrisTask *t = iris_exec_leaves[i];
    if (!t->done && t->kind == IRIS_TASK_SLEEP && t->deadline_ms <= now) {
      if (t->deadline_ms + 5 < sleep_cutoff) {
        sleep_cutoff = t->deadline_ms + 5;
      }
    }
  }
  for (int64_t i = 0; i < count; i++) {
    IrisTask *t = iris_exec_leaves[i];
    if (t->done) {
      /* Cancelled. */
      dropped[ndropped++] = t;
      continue;
    }
    void *value = NULL;
    int finished = 0;
    int64_t when = now;
    switch (t->kind) {
    case IRIS_TASK_SLEEP:
      if (t->deadline_ms <= sleep_cutoff) {
        value = iris_box_i64(0);
        finished = 1;
        when = t->deadline_ms;
      } else {
        int64_t left = t->deadline_ms > now ? t->deadline_ms - now : 0;
        if (wait < 0 || left < wait)
          wait = left;
      }
      break;
    case IRIS_TASK_RECV: {
      IrisChannel *c = t->chan;
      pthread_mutex_lock(&c->mu);
      if (c->count > 0) {
        value = c->buf[c->head];
        c->head = (c->head + 1) % c->cap;
        c->count--;
        if (c->max_cap >= 0)
          pthread_cond_signal(&c->not_full);
        finished = 1;
      }
      pthread_mutex_unlock(&c->mu);
      /* A send wakes the executor; re-check now and then regardless. */
      if (!finished && (wait < 0 || wait > IRIS_EXEC_RECV_RECHECK_MS)) {
        wait = IRIS_EXEC_RECV_RECHECK_MS;
      }
      break;
    }
    case IRIS_TASK_YIELD:
      if (after_idle) {
        value = iris_box_i64(0);
        finished = 1;
      } else {
        wait = 0;
      }
      break;
    case IRIS_TASK_READABLE: {
      int ready = 0;
      iris_sockets_poll(&t->sock, &ready, 1, 0);
      if (ready) {
        value = iris_box_i64(0);
        finished = 1;
      } else if (wait < 0 || wait > IRIS_EXEC_SOCKET_RECHECK_MS) {
        wait = IRIS_EXEC_SOCKET_RECHECK_MS;
      }
      break;
    }
    case IRIS_TASK_WRITABLE: {
      int ready = 0;
      int writable_flag = 1;
      iris_sockets_poll_events(&t->sock, &writable_flag, &ready, 1, 0);
      if (ready) {
        value = iris_box_i64(0);
        finished = 1;
      } else if (wait < 0 || wait > IRIS_EXEC_SOCKET_RECHECK_MS) {
        wait = IRIS_EXEC_SOCKET_RECHECK_MS;
      }
      break;
    }
    default:
      break;
    }
    if (finished) {
      /* Insertion sort on readiness time; stable for equal times. */
      int64_t j = ndone++;
      while (j > 0 && ready_at[j - 1] > when) {
        done[j] = done[j - 1];
        values[j] = values[j - 1];
        ready_at[j] = ready_at[j - 1];
        j--;
      }
      done[j] = t;
      values[j] = value;
      ready_at[j] = when;
    } else {
      iris_exec_leaves[keep++] = t;
    }
  }
  iris_exec_nleaves = keep;
  /* Completing wakes waiters but runs no task, so no leaf is added here. */
  for (int64_t i = 0; i < ndone; i++) {
    iris_async_complete(done[i], values[i], 1);
    iris_task_unref(done[i]);
  }
  for (int64_t i = 0; i < ndropped; i++)
    iris_task_unref(dropped[i]);
  free(done);
  free(values);
  free(ready_at);
  free(dropped);
  *wait_ms = wait;
  return ndone > 0 || ndropped > 0;
}

/* Runs `t` until it waits or finishes, with its own handlers in force. */
static void iris_task_poll(IrisTask *t) {
  IrisHandlerFrame *here = iris_handlers;
  int has_own = t->handlers != NULL;
  if (has_own)
    iris_handlers = t->handlers;
  else
    iris_handlers_keep(here);
  t->handlers = NULL;
  t->poll(t);
  if (!t->done && (has_own || iris_handlers != here))
    t->handlers = iris_handlers;
  else
    iris_handlers_drop(iris_handlers);
  iris_handlers = here;
}

/* Make progress without blocking: poll one ready task, or else complete the
 * leaves whose condition holds (yields first, as the ready queue has just
 * drained). Returns 1 if anything ran; otherwise 0, with *wait_ms set to how
 * long until a leaf may be ready (-1: this thread has no pending leaves). */
static int iris_exec_step(int64_t *wait_ms) {
  *wait_ms = -1;
  IrisUiPool *saved_pool = iris_active_ui_pool;
  iris_active_ui_pool = NULL;
  IrisTask *t = iris_exec_head;
  if (t) {
    iris_exec_head = t->next;
    if (!iris_exec_head)
      iris_exec_tail = NULL;
    t->next = NULL;
    t->scheduled = 0;
    if (!t->done) {
      if (t->kind == IRIS_TASK_ANY)
        iris_exec_finish_any(t);
      else if (t->poll)
        iris_task_poll(t);
    }
    iris_task_unref(t); /* the queue's */
    iris_active_ui_pool = saved_pool;
    return 1;
  }
  int ticked = iris_exec_tick_leaves(1, wait_ms);
  iris_active_ui_pool = saved_pool;
  return ticked;
}

/* Run this thread's executor until `task` is done: `await` outside an
 * `async def`. */
void *iris_async_block_on(void *task) {
  IrisTask *target = (IrisTask *)task;
  if (!target)
    return NULL;
  for (;;) {
    if (target->done)
      return iris_async_result(target);
    int64_t epoch = iris_exec_epoch();
    int64_t wait_ms = -1;
    if (iris_exec_step(&wait_ms))
      continue;
    if (wait_ms < 0) {
      iris_panic(
          "await can never complete: no task is ready, sleeping or receiving, "
          "so the awaited task is waiting on itself or on a task nothing will "
          "finish");
      return NULL;
    }
    iris_exec_idle_wait(epoch, wait_ms);
  }
}

/* ── GPU: `par for` kernels on the CUDA driver (`--gpu cuda`) ─────────────
 * The kernels' PTX is compiled into the program. The driver -- nvcuda.dll,
 * libcuda.so.1 -- is loaded when the first kernel runs and compiles the PTX
 * for the GPU it finds. A capture travels in an 8-byte slot (`sig` gives
 * each one's kind: t tensor, l i64, w i32, c i8, d f64, f f32, b bool,
 * x unread); a tensor is copied to the device with its shape, under a
 * header laid out like IrisTensor's first fields, and copied back after the
 * kernel. A device error (__iris_dev_error) is reported as the CPU reports
 * it. */
typedef int iris_cu_result;
typedef unsigned long long iris_cu_ptr;
static struct {
  int tried, ok;
  char why[512];
  iris_cu_result (*cuInit)(unsigned int);
  iris_cu_result (*cuDeviceGet)(int *, int);
  iris_cu_result (*cuDevicePrimaryCtxRetain)(void **, int);
  iris_cu_result (*cuCtxSetCurrent)(void *);
  iris_cu_result (*cuModuleLoadData)(void **, const void *);
  iris_cu_result (*cuModuleGetFunction)(void **, void *, const char *);
  iris_cu_result (*cuModuleGetGlobal)(iris_cu_ptr *, size_t *, void *,
                                      const char *);
  iris_cu_result (*cuMemAlloc)(iris_cu_ptr *, size_t);
  iris_cu_result (*cuMemFree)(iris_cu_ptr);
  iris_cu_result (*cuMemcpyHtoD)(iris_cu_ptr, const void *, size_t);
  iris_cu_result (*cuMemcpyDtoH)(void *, iris_cu_ptr, size_t);
  iris_cu_result (*cuLaunchKernel)(void *, unsigned, unsigned, unsigned,
                                   unsigned, unsigned, unsigned, unsigned,
                                   void *, void **, void **);
  iris_cu_result (*cuCtxSynchronize)(void);
  iris_cu_result (*cuGetErrorString)(iris_cu_result, const char **);
  void *ctx;
} iris_cu;

static pthread_mutex_t iris_cu_mu = PTHREAD_MUTEX_INITIALIZER;

static const char *iris_cu_error(iris_cu_result r) {
  const char *s = NULL;
  if (iris_cu.cuGetErrorString)
    iris_cu.cuGetErrorString(r, &s);
  return s ? s : "unknown CUDA error";
}

/* Load the driver and make a context on device 0; why it failed in `why`. */
static int iris_cu_init(void) {
  if (iris_cu.tried)
    return iris_cu.ok;
  iris_cu.tried = 1;
#ifdef _WIN32
  void *lib = (void *)LoadLibraryA("nvcuda.dll");
#define IRIS_CU_SYM(n) ((void *)GetProcAddress((HMODULE)lib, n))
#else
  void *lib = dlopen("libcuda.so.1", RTLD_NOW);
  if (!lib)
    lib = dlopen("libcuda.so", RTLD_NOW);
#define IRIS_CU_SYM(n) dlsym(lib, n)
#endif
  if (!lib) {
    snprintf(iris_cu.why, sizeof iris_cu.why,
             "no CUDA driver: this program runs `par for` loops on an NVIDIA "
             "GPU (built with --gpu cuda), "
             "and the driver (%s) is not installed",
#ifdef _WIN32
             "nvcuda.dll"
#else
             "libcuda.so.1"
#endif
    );
    return 0;
  }
#define IRIS_CU_LOAD(field, name)                                              \
  do {                                                                         \
    *(void **)&iris_cu.field = IRIS_CU_SYM(name);                              \
    if (!iris_cu.field) {                                                      \
      snprintf(iris_cu.why, sizeof iris_cu.why, "the CUDA driver has no %s",   \
               name);                                                          \
      return 0;                                                                \
    }                                                                          \
  } while (0)
  IRIS_CU_LOAD(cuGetErrorString, "cuGetErrorString");
  IRIS_CU_LOAD(cuInit, "cuInit");
  IRIS_CU_LOAD(cuDeviceGet, "cuDeviceGet");
  IRIS_CU_LOAD(cuDevicePrimaryCtxRetain, "cuDevicePrimaryCtxRetain");
  IRIS_CU_LOAD(cuCtxSetCurrent, "cuCtxSetCurrent");
  IRIS_CU_LOAD(cuModuleLoadData, "cuModuleLoadData");
  IRIS_CU_LOAD(cuModuleGetFunction, "cuModuleGetFunction");
  IRIS_CU_LOAD(cuModuleGetGlobal, "cuModuleGetGlobal_v2");
  IRIS_CU_LOAD(cuMemAlloc, "cuMemAlloc_v2");
  IRIS_CU_LOAD(cuMemFree, "cuMemFree_v2");
  IRIS_CU_LOAD(cuMemcpyHtoD, "cuMemcpyHtoD_v2");
  IRIS_CU_LOAD(cuMemcpyDtoH, "cuMemcpyDtoH_v2");
  IRIS_CU_LOAD(cuLaunchKernel, "cuLaunchKernel");
  IRIS_CU_LOAD(cuCtxSynchronize, "cuCtxSynchronize");
#undef IRIS_CU_LOAD
#undef IRIS_CU_SYM
  iris_cu_result r = iris_cu.cuInit(0);
  int dev = 0;
  if (r == 0)
    r = iris_cu.cuDeviceGet(&dev, 0);
  if (r == 0)
    r = iris_cu.cuDevicePrimaryCtxRetain(&iris_cu.ctx, dev);
  if (r != 0) {
    snprintf(iris_cu.why, sizeof iris_cu.why, "no usable NVIDIA GPU: %s",
             iris_cu_error(r));
    return 0;
  }
  iris_cu.ok = 1;
  return 1;
}

/* PTX image -> loaded module, for the program's lifetime. */
static struct {
  const char *ptx;
  void *module;
} iris_cu_modules[16];
static int iris_cu_module_count = 0;

static void iris_cu_check(iris_cu_result r, const char *what) {
  if (r != 0)
    iris_runtime_error("E0410", "%s on the GPU failed: %s", what,
                       iris_cu_error(r));
}

/* Device header for a tensor: IrisTensor's first fields. */
typedef struct {
  iris_cu_ptr data, shape;
  int32_t ndim, pad;
  int64_t numel;
} IrisCuTensorHeader;

typedef struct {
  int32_t code, dim;
  int64_t a, b, loc, msg;
} IrisCuError;

void iris_cuda_launch(const char *ptx, const char *kernel, const char *sig,
                      const char *const *panics, int32_t npanics, int64_t start,
                      int64_t end, void *env) {
  if (end <= start)
    return;
  pthread_mutex_lock(&iris_cu_mu);
  if (!iris_cu_init()) {
    pthread_mutex_unlock(&iris_cu_mu);
    iris_runtime_error("E0410", "%s", iris_cu.why);
  }
  iris_cu.cuCtxSetCurrent(iris_cu.ctx);
  void *module = NULL;
  for (int i = 0; i < iris_cu_module_count; i++)
    if (iris_cu_modules[i].ptx == ptx)
      module = iris_cu_modules[i].module;
  if (!module) {
    iris_cu_result r = iris_cu.cuModuleLoadData(&module, ptx);
    if (r != 0) {
      pthread_mutex_unlock(&iris_cu_mu);
      iris_runtime_error("E0410",
                         "the GPU could not load this program's kernels: %s",
                         iris_cu_error(r));
    }
    if (iris_cu_module_count < 16) {
      iris_cu_modules[iris_cu_module_count].ptx = ptx;
      iris_cu_modules[iris_cu_module_count].module = module;
      iris_cu_module_count++;
    }
  }
  pthread_mutex_unlock(&iris_cu_mu);

  void *fn = NULL;
  iris_cu_check(iris_cu.cuModuleGetFunction(&fn, module, kernel),
                "finding the kernel");

  int64_t nslots = (int64_t)strlen(sig);
  uint64_t *slots =
      (uint64_t *)calloc((size_t)(nslots > 0 ? nslots : 1), sizeof(uint64_t));
  IrisTensor **hosts = (IrisTensor **)calloc((size_t)(nslots > 0 ? nslots : 1),
                                             sizeof(IrisTensor *));
  iris_cu_ptr *dev = (iris_cu_ptr *)calloc(
      (size_t)(nslots > 0 ? nslots : 1) * 3, sizeof(iris_cu_ptr));
  for (int64_t k = 0; k < nslots; k++) {
    IrisVal *cap =
        sig[k] == 'x' ? NULL : iris_closure_get_capture((IrisVal *)env, (int)k);
    switch (sig[k]) {
    case 't': {
      IrisTensor *t = (IrisTensor *)cap;
      if (!t)
        iris_runtime_error("E0404",
                           "a `par for` captured a tensor that does not exist");
      hosts[k] = t;
      size_t data_bytes = (size_t)t->numel * sizeof(float),
             shape_bytes = (size_t)t->ndim * sizeof(int64_t);
      iris_cu_check(
          iris_cu.cuMemAlloc(&dev[3 * k], data_bytes ? data_bytes : 4),
          "allocating a tensor");
      iris_cu_check(
          iris_cu.cuMemAlloc(&dev[3 * k + 1], shape_bytes ? shape_bytes : 8),
          "allocating a shape");
      iris_cu_check(
          iris_cu.cuMemAlloc(&dev[3 * k + 2], sizeof(IrisCuTensorHeader)),
          "allocating a tensor header");
      if (data_bytes)
        iris_cu_check(iris_cu.cuMemcpyHtoD(dev[3 * k], t->data, data_bytes),
                      "copying a tensor");
      if (shape_bytes)
        iris_cu_check(
            iris_cu.cuMemcpyHtoD(dev[3 * k + 1], t->shape, shape_bytes),
            "copying a shape");
      IrisCuTensorHeader h = {dev[3 * k], dev[3 * k + 1], t->ndim, 0, t->numel};
      iris_cu_check(iris_cu.cuMemcpyHtoD(dev[3 * k + 2], &h, sizeof h),
                    "copying a tensor header");
      slots[k] = dev[3 * k + 2];
      break;
    }
    case 'l':
      slots[k] = (uint64_t)iris_unbox_i64(cap);
      break;
    case 'w': {
      int32_t v = (int32_t)iris_unbox_i64(cap);
      memcpy(&slots[k], &v, sizeof v);
      break;
    }
    case 'c': {
      int8_t v = (int8_t)iris_unbox_i64(cap);
      memcpy(&slots[k], &v, sizeof v);
      break;
    }
    case 'd': {
      double v = iris_unbox_f64(cap);
      memcpy(&slots[k], &v, sizeof v);
      break;
    }
    case 'f': {
      float v = (float)iris_unbox_f64(cap);
      memcpy(&slots[k], &v, sizeof v);
      break;
    }
    case 'b': {
      uint8_t v = iris_unbox_bool(cap) ? 1 : 0;
      memcpy(&slots[k], &v, sizeof v);
      break;
    }
    default:
      break;
    }
  }
  iris_cu_ptr env_dev = 0;
  iris_cu_check(
      iris_cu.cuMemAlloc(&env_dev, (size_t)(nslots > 0 ? nslots : 1) * 8),
      "allocating the captures");
  iris_cu_check(iris_cu.cuMemcpyHtoD(env_dev, slots,
                                     (size_t)(nslots > 0 ? nslots : 1) * 8),
                "copying the captures");

  iris_cu_ptr err_dev = 0;
  size_t err_size = 0;
  iris_cu_check(iris_cu.cuModuleGetGlobal(&err_dev, &err_size, module,
                                          "__iris_dev_error"),
                "finding the error record");
  IrisCuError rec;
  memset(&rec, 0, sizeof rec);
  iris_cu_check(iris_cu.cuMemcpyHtoD(err_dev, &rec, sizeof rec),
                "clearing the error record");

  /* 256 threads a block; a launch covers at most 2^31-1 blocks. */
  const int64_t per_launch = (int64_t)0x7FFFFFFF * 256;
  for (int64_t s = start; s < end; s += per_launch) {
    int64_t e = end - s > per_launch ? s + per_launch : end;
    unsigned grid = (unsigned)((e - s + 255) / 256);
    void *args[3] = {&s, &e, &env_dev};
    iris_cu_check(
        iris_cu.cuLaunchKernel(fn, grid, 1, 1, 256, 1, 1, 0, NULL, args, NULL),
        "launching the kernel");
  }
  iris_cu_check(iris_cu.cuCtxSynchronize(), "running the kernel");
  iris_cu_check(iris_cu.cuMemcpyDtoH(&rec, err_dev, sizeof rec),
                "reading the error record");

  for (int64_t k = 0; k < nslots; k++) {
    if (sig[k] != 't')
      continue;
    if (hosts[k]->numel)
      iris_cu_check(
          iris_cu.cuMemcpyDtoH(hosts[k]->data, dev[3 * k],
                               (size_t)hosts[k]->numel * sizeof(float)),
          "copying a tensor back");
    iris_cu.cuMemFree(dev[3 * k]);
    iris_cu.cuMemFree(dev[3 * k + 1]);
    iris_cu.cuMemFree(dev[3 * k + 2]);
  }
  iris_cu.cuMemFree(env_dev);
  free(slots);
  free(hosts);
  free(dev);

  if (rec.code == 0)
    return;
  /* The GPU's error, reported as the CPU reports it, at its position. */
  *iris_loc_slot() = rec.loc;
  switch (rec.code) {
  case 1:
    if (rec.dim < 0)
      iris_runtime_error("E0403", "index %lld is out of bounds for length %lld",
                         (long long)rec.a, (long long)rec.b);
    iris_runtime_error(
        "E0403", "index %lld is out of bounds for dimension %d of length %lld",
        (long long)rec.a, (int)rec.dim, (long long)rec.b);
    break;
  case 2:
    iris_runtime_error("E0403",
                       "a tensor of rank %lld takes %lld indices, or one flat "
                       "index, but %lld were given",
                       (long long)rec.b, (long long)rec.b, (long long)rec.a);
    break;
  case 3:
    iris_overflow_abort(rec.dim, rec.a, rec.b);
    break;
  case 4:
    iris_runtime_error("E0402", "division by zero");
    break;
  case 5:
    iris_panic(rec.msg >= 0 && rec.msg < npanics ? panics[rec.msg]
                                                 : "panic in GPU code");
    break;
  case 6:
    iris_runtime_error("E0410",
                       "out of GPU memory: a tensor of %lld bytes did not fit",
                       (long long)rec.a);
    break;
  case 7:
    iris_runtime_error("E0404", "tensor sizes differ: %lld and %lld elements",
                       (long long)rec.a, (long long)rec.b);
    break;
  default:
    iris_runtime_error("E0410", "the GPU reported error %d", (int)rec.code);
    break;
  }
}

#include "iris_ext_runtime.h"

/* ── Stepping backwards in a native program ───────────────────────────────
 *
 * A program built for `iris dap` calls iris_debug_line as each source line
 * begins. That numbers the lines in the order they run, so the debugger
 * can run the program again up to any of them (src/dap_native.rs). Only the
 * first thread counts: the others do not run in the same order twice. */

typedef struct {
    int64_t tick; /* the number of the line's start; 0 when there is none */
    int64_t line; /* its file and line, as file << 32 | line */
} IrisDebugVisit;

typedef struct {
    uintptr_t at;      /* the address of the call's own slot */
    int64_t serial;    /* which call it is; a later one can have the slot */
    IrisDebugVisit last, before;
} IrisDebugCall;

typedef struct {
    int64_t last, before; /* when the line was last begun, and the time before */
} IrisDebugLine;

static IRIS_THREAD_LOCAL int iris_debug_here; /* 1: the first thread, 2: another */
static int64_t iris_debug_claimed;
static int64_t iris_debug_now, iris_debug_serial, iris_debug_goal;
static IrisDebugCall *iris_debug_calls;
static size_t iris_debug_depth, iris_debug_room;
static IrisDebugLine **iris_debug_files;
static size_t *iris_debug_sizes, iris_debug_file_count;
static int64_t iris_debug_found_line;

/* What only the debugger calls; the linker would leave it out. */
int64_t iris_debug_back(uint64_t sp, int64_t begun);
int64_t iris_debug_last(int64_t line, int64_t begun);
int64_t iris_debug_found(void);
int64_t iris_debug_count(void);
static void *const iris_debug_asks[] = {(void *)iris_debug_back, (void *)iris_debug_last,
                                        (void *)iris_debug_found, (void *)iris_debug_count};
static void *const *volatile iris_debug_asked;

/* The debugger stops here, at the line it asked for. */
#if defined(_MSC_VER)
__declspec(noinline)
#else
__attribute__((noinline))
#endif
void iris_debug_stop(void) {
#if !defined(_MSC_VER)
    __asm__ volatile("");
#endif
}

static void *iris_debug_grow(void *old, size_t from, size_t to, size_t size) {
    char *more = (char *)realloc(old, to * size);
    if (!more) abort();
    memset(more + from * size, 0, (to - from) * size);
    return more;
}

static IrisDebugLine *iris_debug_visits(int64_t line) {
    size_t file = (size_t)(line >> 32), at = (size_t)(line & 0xffffffff);
    if (file >= iris_debug_file_count) {
        iris_debug_files = (IrisDebugLine **)iris_debug_grow(
            iris_debug_files, iris_debug_file_count, file + 1, sizeof *iris_debug_files);
        iris_debug_sizes = (size_t *)iris_debug_grow(
            iris_debug_sizes, iris_debug_file_count, file + 1, sizeof *iris_debug_sizes);
        iris_debug_file_count = file + 1;
    }
    if (at >= iris_debug_sizes[file]) {
        size_t size = at + at / 2 + 64;
        iris_debug_files[file] = (IrisDebugLine *)iris_debug_grow(
            iris_debug_files[file], iris_debug_sizes[file], size, sizeof(IrisDebugLine));
        iris_debug_sizes[file] = size;
    }
    return &iris_debug_files[file][at];
}

/* `slot` is a variable of the calling function, 0 when the call begins. */
void iris_debug_line(int64_t line, int64_t *slot) {
    if (iris_debug_here != 1) {
        if (iris_debug_here == 2) return;
        if (iris_atom_add_i64(&iris_debug_claimed, 1) != 0) {
            iris_debug_here = 2;
            return;
        }
        iris_debug_here = 1;
        iris_debug_asked = iris_debug_asks;
        const char *goal = getenv("IRIS_DEBUG_STOP_AT");
        iris_debug_goal = goal ? strtoll(goal, NULL, 10) : 0;
    }
    /* The stack grows down: calls below this one have returned. */
    uintptr_t at = (uintptr_t)slot;
    while (iris_debug_depth > 0) {
        IrisDebugCall *top = &iris_debug_calls[iris_debug_depth - 1];
        if (top->at > at || (top->at == at && top->serial == *slot)) break;
        iris_debug_depth--;
    }
    IrisDebugCall *call;
    if (*slot == 0) {
        if (iris_debug_depth == iris_debug_room) {
            size_t room = iris_debug_room * 2 + 64;
            iris_debug_calls = (IrisDebugCall *)iris_debug_grow(
                iris_debug_calls, iris_debug_room, room, sizeof *iris_debug_calls);
            iris_debug_room = room;
        }
        *slot = ++iris_debug_serial;
        call = &iris_debug_calls[iris_debug_depth++];
        memset(call, 0, sizeof *call);
        call->at = at;
        call->serial = *slot;
    } else {
        /* Not there after its thread has changed stacks: then it has no past. */
        if (iris_debug_depth == 0) return;
        call = &iris_debug_calls[iris_debug_depth - 1];
        if (call->serial != *slot) return;
        /* The line goes on, after a call or in another branch of it. */
        if (call->last.line == line) return;
    }
    IrisDebugLine *visits = iris_debug_visits(line);
    visits->before = visits->last;
    visits->last = ++iris_debug_now;
    call->before = call->last;
    call->last.tick = iris_debug_now;
    call->last.line = line;
    if (iris_debug_now == iris_debug_goal) iris_debug_stop();
}

/* The number of the line begun before the one the program is stopped at, in
 * the call whose stack ends at `sp` or in one that led to it; 0 when it is the
 * first. `begun` says that the present line has been counted already, as it is
 * after iris_debug_stop. -1: the thread that asks is not the first. */
int64_t iris_debug_back(uint64_t sp, int64_t begun) {
    iris_debug_found_line = 0;
    if (iris_debug_here != 1) return -1;
    for (size_t i = iris_debug_depth; i-- > 0;) {
        IrisDebugCall *call = &iris_debug_calls[i];
        if (call->at < sp) continue;
        IrisDebugVisit visit = begun ? call->before : call->last;
        begun = 0;
        if (visit.tick == 0) continue;
        iris_debug_found_line = visit.line;
        return visit.tick;
    }
    return 0;
}

/* When `line` was last begun, before the present one; 0: never. */
int64_t iris_debug_last(int64_t line, int64_t begun) {
    if (iris_debug_here != 1) return -1;
    size_t file = (size_t)(line >> 32), at = (size_t)(line & 0xffffffff);
    if (file >= iris_debug_file_count || at >= iris_debug_sizes[file]) return 0;
    IrisDebugLine *visits = &iris_debug_files[file][at];
    return begun && visits->last == iris_debug_now ? visits->before : visits->last;
}

/* The line that iris_debug_back found, and how many have begun. */
int64_t iris_debug_found(void) { return iris_debug_found_line; }
int64_t iris_debug_count(void) { return iris_debug_now; }
