/* iris_ml_dynload.h — lazy runtime loading of ML backend shared libraries.
 *
 * WHY THIS EXISTS
 * ---------------
 * The ML backends used to be selected at *compile* time via -DONNX_RUNTIME_ENABLED
 * / -DTENSORFLOW_ENABLED / -DLIBTORCH_ENABLED and bound at *link* time via
 * -lonnxruntime / -ltensorflow. That had two costs:
 *
 *   1. `iris_runtime.o` differed depending on which SDKs happened to be installed
 *      on the build machine, so there was no single object we could prebuild and
 *      ship — which in turn forced every user to have a C compiler.
 *   2. A binary built with ONNX enabled hard-required onnxruntime.dll at process
 *      start, even for programs that never touch ML.
 *
 * Now the SDK headers describe the ABI at compile time, and the actual library is
 * resolved on first use with dlopen/LoadLibrary. Nothing links against an ML SDK.
 * If the library is absent, the entry points fail gracefully with a clear message
 * instead of the process refusing to start.
 *
 * This follows the same pattern already used for SQLite in iris_runtime.c
 * (fn_##name typedef + p_##name pointer + LOAD macro).
 *
 * Header-only on purpose: each translation unit that needs a backend gets its own
 * handle and pointer table. onnx_shim.c uses only the ORT half, tf_shim.c only the
 * TF half, so there is no duplicated state in practice and no extra object file.
 */

#ifndef IRIS_ML_DYNLOAD_H
#define IRIS_ML_DYNLOAD_H

#include <stdio.h>
#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#include <windows.h>
#include <aclapi.h>
#define IRIS_DL_OPEN(path)      ((void*)LoadLibraryA(path))
#define IRIS_DL_SYM(h, name)    ((void*)GetProcAddress((HMODULE)(h), (name)))
#else
#include <dlfcn.h>
#define IRIS_DL_OPEN(path)      dlopen((path), RTLD_LAZY)
#define IRIS_DL_SYM(h, name)    dlsym((h), (name))
#endif

/* Run a loader exactly once per process. Concurrent first callers wait until it
 * has finished and then see everything it stored. A plain "attempted" flag set
 * before loading let a second thread return "not found" while the first was
 * still loading, and raced on the stored pointers. */
#ifdef _WIN32
typedef INIT_ONCE iris_dl_once_t;
#define IRIS_DL_ONCE_INIT INIT_ONCE_STATIC_INIT
typedef struct { void (*fn)(void); } iris_dl_once_job;
static BOOL CALLBACK iris_dl_once_thunk(PINIT_ONCE once, PVOID job, PVOID* ctx) {
    (void)once;
    (void)ctx;
    ((iris_dl_once_job*)job)->fn();
    return TRUE;
}
static void iris_dl_once(iris_dl_once_t* once, void (*fn)(void)) {
    iris_dl_once_job job = {fn};
    InitOnceExecuteOnce(once, iris_dl_once_thunk, &job, NULL);
}
#else
#include <pthread.h>
typedef pthread_once_t iris_dl_once_t;
#define IRIS_DL_ONCE_INIT PTHREAD_ONCE_INIT
static void iris_dl_once(iris_dl_once_t* once, void (*fn)(void)) { pthread_once(once, fn); }
#endif

#ifdef _WIN32
/* Whether the current user or an administrator owns the file. Any user of the
 * computer may create a folder in C:\, so its place alone proves nothing. */
static int iris_dl_trusted_owner(const char* path) {
    PSID owner = NULL;
    PSECURITY_DESCRIPTOR descriptor = NULL;
    if (GetNamedSecurityInfoA((char*)path, SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION, &owner, NULL, NULL,
                              NULL, &descriptor) != ERROR_SUCCESS)
        return 0;
    int trusted = IsWellKnownSid(owner, WinBuiltinAdministratorsSid) || IsWellKnownSid(owner, WinLocalSystemSid);
    HANDLE token = NULL;
    if (!trusted && OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token)) {
        union { TOKEN_USER user; char bytes[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE]; } me;
        DWORD size = 0;
        trusted = GetTokenInformation(token, TokenUser, &me, sizeof(me), &size) && EqualSid(owner, me.user.User.Sid);
        CloseHandle(token);
    }
    LocalFree(descriptor);
    return trusted;
}

/* The library in one folder, or NULL. What it depends on may lie next to it. */
static void* iris_dl_open_in(const char* dir, size_t dir_len, const char* lib_name, int any_owner) {
    char path[1024];
    int n = snprintf(path, sizeof(path), "%.*s\\%s", (int)dir_len, dir, lib_name);
    if (n <= 0 || n >= (int)sizeof(path) || GetFileAttributesA(path) == INVALID_FILE_ATTRIBUTES) return NULL;
    if (!any_owner && !iris_dl_trusted_owner(path)) return NULL;
    return (void*)LoadLibraryExA(path, NULL, LOAD_WITH_ALTERED_SEARCH_PATH);
}

/* Windows 11 has an old onnxruntime.dll of its own, and loading by name finds it
 * before any copy on PATH. Look for one that somebody installed first: next to
 * the program, in the folders of PATH outside Windows, in C:\<sdk_name>\lib. */
static void* iris_dl_open_installed(const char* sdk_name, const char* lib_name) {
    char dir[1024], windows[MAX_PATH];
    void* lib = NULL;
    DWORD exe_len = GetModuleFileNameA(NULL, dir, sizeof(dir));
    while (exe_len > 0 && exe_len < sizeof(dir) && dir[exe_len - 1] != '\\') --exe_len;
    if (exe_len > 0 && exe_len < sizeof(dir)) lib = iris_dl_open_in(dir, exe_len - 1, lib_name, 1);

    UINT windows_len = GetWindowsDirectoryA(windows, sizeof(windows));
    const char* at = getenv("PATH");
    while (!lib && at && *at) {
        size_t len = strcspn(at, ";");
        const char* next = at[len] ? at + len + 1 : at + len;
        if (len > 2 && len < sizeof(dir)) {
            for (size_t i = 0; i < len; ++i) dir[i] = at[i] == '/' ? '\\' : at[i];
            dir[len] = '\0';
            int absolute = dir[1] == ':' || (dir[0] == '\\' && dir[1] == '\\');
            int of_windows = windows_len > 0 && windows_len < sizeof(windows) &&
                             _strnicmp(dir, windows, windows_len) == 0 &&
                             (dir[windows_len] == '\\' || dir[windows_len] == '\0');
            if (absolute && !of_windows) lib = iris_dl_open_in(dir, len, lib_name, 0);
        }
        at = next;
    }
    if (!lib) {
        int n = snprintf(dir, sizeof(dir), "C:\\%s\\lib", sdk_name);
        if (n > 0 && n < (int)sizeof(dir)) lib = iris_dl_open_in(dir, (size_t)n, lib_name, 0);
    }
    return lib;
}
#endif

/* Try each candidate name in order; return the first that loads, or NULL. */
static void* iris_dl_open_any(const char* const* candidates, int n) {
    for (int i = 0; i < n; ++i) {
        void* h = IRIS_DL_OPEN(candidates[i]);
        if (h) return h;
    }
    return NULL;
}

/* Probe ~/.iris/sdks/<sdk_name>/{lib/,}<lib_name> and $IRIS_HOME/sdks/... */
static void* iris_dl_open_from_iris_sdk(const char* sdk_name, const char* lib_name) {
    char buf[1024];
    const char* iris_home = getenv("IRIS_HOME");
    if (iris_home && iris_home[0]) {
#ifdef _WIN32
        int n = snprintf(buf, sizeof(buf), "%s\\sdks\\%s\\lib\\%s", iris_home, sdk_name, lib_name);
        if (n > 0 && n < (int)sizeof(buf)) { void* h = IRIS_DL_OPEN(buf); if (h) return h; }
        n = snprintf(buf, sizeof(buf), "%s\\sdks\\%s\\%s", iris_home, sdk_name, lib_name);
        if (n > 0 && n < (int)sizeof(buf)) { void* h = IRIS_DL_OPEN(buf); if (h) return h; }
#else
        int n = snprintf(buf, sizeof(buf), "%s/sdks/%s/lib/%s", iris_home, sdk_name, lib_name);
        if (n > 0 && n < (int)sizeof(buf)) { void* h = IRIS_DL_OPEN(buf); if (h) return h; }
        n = snprintf(buf, sizeof(buf), "%s/sdks/%s/%s", iris_home, sdk_name, lib_name);
        if (n > 0 && n < (int)sizeof(buf)) { void* h = IRIS_DL_OPEN(buf); if (h) return h; }
#endif
    }
#ifdef _WIN32
    const char* home = getenv("USERPROFILE");
    if (home && home[0]) {
        int n = snprintf(buf, sizeof(buf), "%s\\.iris\\sdks\\%s\\lib\\%s", home, sdk_name, lib_name);
        if (n > 0 && n < (int)sizeof(buf)) { void* h = IRIS_DL_OPEN(buf); if (h) return h; }
        n = snprintf(buf, sizeof(buf), "%s\\.iris\\sdks\\%s\\%s", home, sdk_name, lib_name);
        if (n > 0 && n < (int)sizeof(buf)) { void* h = IRIS_DL_OPEN(buf); if (h) return h; }
    }
#else
    const char* home = getenv("HOME");
    if (home && home[0]) {
        int n = snprintf(buf, sizeof(buf), "%s/.iris/sdks/%s/lib/%s", home, sdk_name, lib_name);
        if (n > 0 && n < (int)sizeof(buf)) { void* h = IRIS_DL_OPEN(buf); if (h) return h; }
        n = snprintf(buf, sizeof(buf), "%s/.iris/sdks/%s/%s", home, sdk_name, lib_name);
        if (n > 0 && n < (int)sizeof(buf)) { void* h = IRIS_DL_OPEN(buf); if (h) return h; }
    }
#endif
#ifdef _WIN32
    return iris_dl_open_installed(sdk_name, lib_name);
#else
    return NULL;
#endif
}

/* ------------------------------------------------------------------------- */
/* ONNX Runtime                                                              */
/* ------------------------------------------------------------------------- */
/* The whole ORT C API hangs off a single exported symbol, OrtGetApiBase().
 * Everything else is a function pointer inside the returned OrtApi struct, so
 * exactly one dlsym is required. */

#include "onnxruntime_c_api.h"

typedef const OrtApiBase* (ORT_API_CALL* fn_OrtGetApiBase)(void);

static const OrtApi* iris_ort_api_value;

/* Load onnxruntime and store its API table in iris_ort_api_value. Runs once. */
static void iris_ort_api_load(void) {
    static const char* const candidates[] = {
#ifdef _WIN32
        "onnxruntime.dll", /* the copy that comes with Windows */
#elif defined(__APPLE__)
        "libonnxruntime.dylib",
        "/usr/local/lib/libonnxruntime.dylib",
        "/opt/homebrew/lib/libonnxruntime.dylib",
#else
        "libonnxruntime.so",
        "libonnxruntime.so.1",
        "/usr/local/lib/libonnxruntime.so",
#endif
    };

    void* lib = iris_dl_open_from_iris_sdk(
        "onnxruntime",
#ifdef _WIN32
        "onnxruntime.dll"
#elif defined(__APPLE__)
        "libonnxruntime.dylib"
#else
        "libonnxruntime.so"
#endif
    );
    if (!lib) {
        lib = iris_dl_open_any(candidates,
                               (int)(sizeof(candidates) / sizeof(candidates[0])));
    }
    if (!lib) {
        fprintf(stderr,
                "iris: ONNX Runtime not found. Run `iris setup ml` or ensure the "
                "onnxruntime shared library is on the library search path.\n");
        return;
    }

    fn_OrtGetApiBase get_base = (fn_OrtGetApiBase)IRIS_DL_SYM(lib, "OrtGetApiBase");
    if (!get_base) {
        fprintf(stderr, "iris: onnxruntime loaded but OrtGetApiBase is missing — "
                        "the library may be corrupt or not ONNX Runtime.\n");
        return;
    }

    const OrtApiBase* base = get_base();
    if (!base || !base->GetApi) {
        fprintf(stderr, "iris: OrtGetApiBase() returned no API table.\n");
        return;
    }

    /* Negotiate downward: GetApi(v) returns NULL when the loaded library is older
     * than v. Walking down lets one IRIS build work against a range of ORT
     * versions instead of pinning the exact one present at compile time — which
     * the old statically-linked path could not do. ONNX Runtime 1.N knows the
     * versions up to N and prints an error for each newer one, so start there. */
    uint32_t newest = ORT_API_VERSION;
    const char* release = base->GetVersionString ? base->GetVersionString() : NULL;
    if (release && strncmp(release, "1.", 2) == 0) {
        unsigned long minor = strtoul(release + 2, NULL, 10);
        if (minor >= 1 && minor < newest) newest = (uint32_t)minor;
    }
    for (uint32_t v = newest; v >= 1; --v) {
        const OrtApi* api = base->GetApi(v);
        if (api) {
            iris_ort_api_value = api;
            return;
        }
    }

    fprintf(stderr,
            "iris: onnxruntime is too old — no compatible API version "
            "(IRIS was built against %d).\n", ORT_API_VERSION);
    return;
}

/* Returns the ORT API table, or NULL if onnxruntime could not be loaded. The
 * outcome is cached, so a missing library is reported once. */
static const OrtApi* iris_ort_api(void) {
    static iris_dl_once_t once = IRIS_DL_ONCE_INIT;
    iris_dl_once(&once, iris_ort_api_load);
    return iris_ort_api_value;
}


/* ------------------------------------------------------------------------- */
/* TensorFlow                                                                */
/* ------------------------------------------------------------------------- */
/* The TF C API is flat (plain exported TF_* functions), so each one needs its
 * own dlsym. We declare the ABI by hand rather than vendoring c_api.h: the
 * surface IRIS uses is small and the TF C ABI is stable across releases.
 *
 * The p_##name / #define pair means tf_shim.c's body needs no changes — a call
 * to TF_NewGraph() resolves to (*p_TF_NewGraph)(). */

typedef struct TF_Graph TF_Graph;
typedef struct TF_Session TF_Session;
typedef struct TF_SessionOptions TF_SessionOptions;
typedef struct TF_Status TF_Status;
typedef struct TF_Tensor TF_Tensor;
typedef struct TF_Operation TF_Operation;
typedef struct TF_Buffer {
    const void* data;
    size_t length;
    void (*data_deallocator)(void* data, size_t length);
} TF_Buffer;

typedef struct TF_Output {
    TF_Operation* oper;
    int index;
} TF_Output;

/* Only the values IRIS references. */
#define TF_FLOAT  1
#define TF_DOUBLE 2
#define TF_INT32  3
#define TF_UINT8  4
#define TF_INT16  5
#define TF_INT8   6
#define TF_INT64  9
#define TF_BOOL   10
#define TF_UINT16 17
#define TF_UINT32 22
#define TF_UINT64 23
#define TF_OK     0
typedef int TF_DataType;
typedef int TF_Code;

typedef void (*TF_DeallocatorFn)(void* data, size_t len, void* arg);

#define IRIS_TF_FUNCS(X)                                                                   \
    X(TF_Status*,   TF_NewStatus,      (void))                                             \
    X(void,         TF_DeleteStatus,   (TF_Status*))                                       \
    X(void,         TF_SetStatus,      (TF_Status*, TF_Code, const char*))                 \
    X(TF_Code,      TF_GetCode,        (const TF_Status*))                                 \
    X(const char*,  TF_Message,        (const TF_Status*))                                 \
    X(TF_Graph*,    TF_NewGraph,       (void))                                             \
    X(void,         TF_DeleteGraph,    (TF_Graph*))                                        \
    X(TF_SessionOptions*, TF_NewSessionOptions, (void))                                    \
    X(void,         TF_DeleteSessionOptions, (TF_SessionOptions*))                         \
    X(TF_Session*,  TF_LoadSessionFromSavedModel,                                          \
        (const TF_SessionOptions*, const TF_Buffer*, const char*,                          \
         const char* const*, int, TF_Graph*, TF_Buffer*, TF_Status*))                      \
    X(void,         TF_CloseSession,   (TF_Session*, TF_Status*))                          \
    X(void,         TF_DeleteSession,  (TF_Session*, TF_Status*))                          \
    X(void,         TF_SessionRun,                                                         \
        (TF_Session*, const TF_Buffer*, const TF_Output*, TF_Tensor* const*, int,          \
         const TF_Output*, TF_Tensor**, int, const TF_Operation* const*, int,              \
         TF_Buffer*, TF_Status*))                                                          \
    X(TF_Tensor*,   TF_NewTensor,                                                          \
        (TF_DataType, const int64_t*, int, void*, size_t, TF_DeallocatorFn, void*))        \
    X(void,         TF_DeleteTensor,   (TF_Tensor*))                                       \
    X(void*,        TF_TensorData,     (const TF_Tensor*))                                 \
    X(int,          TF_NumDims,        (const TF_Tensor*))                                 \
    X(int64_t,      TF_Dim,            (const TF_Tensor*, int))                            \
    X(TF_DataType,  TF_TensorType,     (const TF_Tensor*))                                 \
    X(TF_Buffer*,   TF_NewBuffer,      (void))                                             \
    X(void,         TF_DeleteBuffer,   (TF_Buffer*))                                       \
    X(TF_Operation*, TF_GraphOperationByName, (TF_Graph*, const char*))                    \
    X(int,          TF_OperationNumOutputs, (TF_Operation*))                               \
    X(TF_Operation*, TF_GraphNextOperation, (TF_Graph*, size_t*))                          \
    X(const char*,  TF_OperationName,  (TF_Operation*))                                    \
    X(const char*,  TF_OperationOpType, (TF_Operation*))

/* Declare fn_NAME typedefs and p_NAME pointers. */
#define IRIS_TF_DECL(ret, name, args) typedef ret (*fn_##name) args; static fn_##name p_##name;
IRIS_TF_FUNCS(IRIS_TF_DECL)
#undef IRIS_TF_DECL

static int iris_tf_state; /* 0 unavailable, 1 ready */

/* Load TensorFlow and its p_TF_* pointers, setting iris_tf_state. Runs once. */
static void iris_tf_load(void) {

    static const char* const candidates[] = {
#ifdef _WIN32
        "tensorflow.dll",
#elif defined(__APPLE__)
        "libtensorflow.dylib",
        "/usr/local/lib/libtensorflow.dylib",
#else
        "libtensorflow.so",
        "libtensorflow.so.2",
        "/usr/local/lib/libtensorflow.so",
#endif
    };

    void* lib = iris_dl_open_from_iris_sdk(
        "tensorflow",
#ifdef _WIN32
        "tensorflow.dll"
#elif defined(__APPLE__)
        "libtensorflow.dylib"
#else
        "libtensorflow.so"
#endif
    );
    if (!lib) {
        lib = iris_dl_open_any(candidates,
                               (int)(sizeof(candidates) / sizeof(candidates[0])));
    }
    if (!lib) {
        fprintf(stderr,
                "iris: TensorFlow not found. Install the TensorFlow C library and "
                "ensure it is on the library search path.\n");
        return;
    }

    int missing = 0;
#define IRIS_TF_LOAD(ret, name, args)                                     \
    p_##name = (fn_##name)IRIS_DL_SYM(lib, #name);                        \
    if (!p_##name) { fprintf(stderr, "iris: TensorFlow symbol '%s' not found\n", #name); missing = 1; }
    IRIS_TF_FUNCS(IRIS_TF_LOAD)
#undef IRIS_TF_LOAD

    if (missing) {
        fprintf(stderr, "iris: TensorFlow library is missing required symbols — "
                        "version mismatch?\n");
        return;
    }

    iris_tf_state = 1;
}

/* Returns 1 if TensorFlow is usable, 0 otherwise. Caches the outcome. */
static int iris_tf_available(void) {
    static iris_dl_once_t once = IRIS_DL_ONCE_INIT;
    iris_dl_once(&once, iris_tf_load);
    return iris_tf_state;
}

/* Route the plain TF_* spellings in tf_shim.c through the loaded pointers. */
#define IRIS_TF_ALIAS(ret, name, args) name
#define TF_NewStatus                  (*p_TF_NewStatus)
#define TF_DeleteStatus               (*p_TF_DeleteStatus)
#define TF_SetStatus                  (*p_TF_SetStatus)
#define TF_GetCode                    (*p_TF_GetCode)
#define TF_Message                    (*p_TF_Message)
#define TF_NewGraph                   (*p_TF_NewGraph)
#define TF_DeleteGraph                (*p_TF_DeleteGraph)
#define TF_NewSessionOptions          (*p_TF_NewSessionOptions)
#define TF_DeleteSessionOptions       (*p_TF_DeleteSessionOptions)
#define TF_LoadSessionFromSavedModel  (*p_TF_LoadSessionFromSavedModel)
#define TF_CloseSession               (*p_TF_CloseSession)
#define TF_DeleteSession              (*p_TF_DeleteSession)
#define TF_SessionRun                 (*p_TF_SessionRun)
#define TF_NewTensor                  (*p_TF_NewTensor)
#define TF_DeleteTensor               (*p_TF_DeleteTensor)
#define TF_TensorData                 (*p_TF_TensorData)
#define TF_NumDims                    (*p_TF_NumDims)
#define TF_Dim                        (*p_TF_Dim)
#define TF_TensorType                 (*p_TF_TensorType)
#define TF_NewBuffer                  (*p_TF_NewBuffer)
#define TF_DeleteBuffer               (*p_TF_DeleteBuffer)
#define TF_GraphOperationByName       (*p_TF_GraphOperationByName)
#define TF_OperationNumOutputs        (*p_TF_OperationNumOutputs)
#define TF_GraphNextOperation         (*p_TF_GraphNextOperation)
#define TF_OperationName              (*p_TF_OperationName)
#define TF_OperationOpType            (*p_TF_OperationOpType)

#endif /* IRIS_ML_DYNLOAD_H */
