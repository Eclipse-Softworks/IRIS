#include "onnx_shim.h"
#include "iris_runtime.h"
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef _WIN32
#include <windows.h>
#endif

// ONNX Runtime is resolved lazily at runtime (dlopen/LoadLibrary) rather than
// linked. iris_ml_dynload.h pulls in the vendored ORT C API header for the ABI
// layout and provides iris_ort_api(), which returns NULL when onnxruntime is
// unavailable. Nothing here creates a link-time dependency on the SDK.
#include "iris_ml_dynload.h"

// Ownership rules for this file
// -----------------------------
// * Every OrtStatus returned by the API is either NULL or released exactly
//   once, through onnx_fail() or ReleaseStatus. ORT marks these functions
//   warn_unused_result on non-Windows targets.
// * Every function acquires resources in order and releases them on a single
//   cleanup path, so a failure at any step returns nothing allocated.
// * Strings ORT allocates with the session allocator go back through
//   AllocatorFree. Strings handed to IRIS are copied into the IRIS allocator.
// * iris_onnx_session_run() leaves *outputs NULL and *n_outputs 0 on failure.
//   Callers free(*outputs) after a failed run, so it must never dangle.

typedef struct {
    OrtEnv* env;
    OrtSession* session;
    OrtAllocator* allocator; // ORT's default allocator. Owned by ORT, not released.
    OrtSessionOptions* sess_opts;
} ONNXModel;

// Report a failed ORT call and release its status. Always returns -1.
static int onnx_fail(const OrtApi* ort, OrtStatus* status, const char* what) {
    const char* msg = status ? ort->GetErrorMessage(status) : NULL;
    fprintf(stderr, "iris: ORT %s failed%s%s\n", what, msg ? ": " : "", msg ? msg : "");
    if (status) ort->ReleaseStatus(status);
    return -1;
}

static void onnx_allocator_free(const OrtApi* ort, OrtAllocator* allocator, void* p) {
    if (!p || !allocator) return;
    OrtStatus* status = ort->AllocatorFree(allocator, p);
    if (status) onnx_fail(ort, status, "AllocatorFree");
}

void* iris_onnx_session_create(const char* model_path) {
    iris_sandbox_require_ffi("onnxruntime");
    if (!model_path || !*model_path) {
        fprintf(stderr, "iris: ORT CreateSession failed: no model path\n");
        return NULL;
    }
    iris_sandbox_require_fs_read(model_path);
    const OrtApi* ort = iris_ort_api();
    if (!ort) return NULL;

    OrtEnv* env = NULL;
    OrtSessionOptions* sess_opts = NULL;
    OrtSession* session = NULL;
    OrtAllocator* allocator = NULL;
    ONNXModel* m = NULL;
    OrtStatus* status = NULL;

    status = ort->CreateEnv(ORT_LOGGING_LEVEL_WARNING, "iris", &env);
    if (status) { onnx_fail(ort, status, "CreateEnv"); goto fail; }
    // ORT sends usage telemetry unless told not to, and where it cannot
    // upload (ORT 1.32 on Linux) it buffers an event per session and failed
    // run. IRIS turns it off; IRIS_ONNX_TELEMETRY=1 keeps ORT's default.
    // A failure here only leaves ORT's default in place.
    {
        const char* keep = getenv("IRIS_ONNX_TELEMETRY");
        if (!keep || strcmp(keep, "1") != 0) {
            status = ort->DisableTelemetryEvents(env);
            if (status) onnx_fail(ort, status, "DisableTelemetryEvents");
        }
    }
    status = ort->CreateSessionOptions(&sess_opts);
    if (status) { onnx_fail(ort, status, "CreateSessionOptions"); goto fail; }
    status = ort->SetIntraOpNumThreads(sess_opts, 1);
    if (status) { onnx_fail(ort, status, "SetIntraOpNumThreads"); goto fail; }

#ifdef _WIN32
    {
        int w_len = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, model_path, -1, NULL, 0);
        wchar_t* w_model_path = w_len > 0 ? malloc(sizeof(wchar_t) * (size_t)w_len) : NULL;
        if (!w_model_path ||
            MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, model_path, -1, w_model_path, w_len) != w_len) {
            fprintf(stderr, "iris: failed to convert model path to wide string\n");
            free(w_model_path);
            goto fail;
        }
        status = ort->CreateSession(env, w_model_path, sess_opts, &session);
        free(w_model_path);
    }
#else
    status = ort->CreateSession(env, model_path, sess_opts, &session);
#endif
    if (status) { onnx_fail(ort, status, "CreateSession"); goto fail; }

    status = ort->GetAllocatorWithDefaultOptions(&allocator);
    if (status) { onnx_fail(ort, status, "GetAllocatorWithDefaultOptions"); goto fail; }
    if (!allocator) {
        fprintf(stderr, "iris: ORT GetAllocatorWithDefaultOptions failed: no allocator\n");
        goto fail;
    }

    m = malloc(sizeof(*m));
    if (!m) {
        fprintf(stderr, "iris: ORT session: out of memory\n");
        goto fail;
    }
    m->env = env;
    m->session = session;
    m->allocator = allocator;
    m->sess_opts = sess_opts;
    return (void*)m;

fail:
    if (session) ort->ReleaseSession(session);
    if (sess_opts) ort->ReleaseSessionOptions(sess_opts);
    if (env) ort->ReleaseEnv(env);
    return NULL;
}

// Copy one ORT output into a new IrisTensor (float32), converting numeric
// element types. Returns 0 and sets *out, or -1 with nothing allocated.
static int onnx_copy_output(const OrtApi* ort, const OrtValue* value, size_t index, IrisTensor** out) {
    OrtTensorTypeAndShapeInfo* info = NULL;
    ONNXTensorElementDataType type = ONNX_TENSOR_ELEMENT_DATA_TYPE_UNDEFINED;
    int64_t* shape = NULL;
    size_t ndim = 0;
    void* data = NULL;
    IrisTensor* t = NULL;
    int64_t n = 0;
    OrtStatus* status = NULL;
    int rc = -1;
    *out = NULL;

    if (!value) {
        fprintf(stderr, "iris: ORT Run returned no value for output %zu\n", index);
        return -1;
    }
    status = ort->GetTensorTypeAndShape(value, &info);
    if (status) { onnx_fail(ort, status, "GetTensorTypeAndShape"); goto done; }

    status = ort->GetTensorElementType(info, &type);
    if (status) { onnx_fail(ort, status, "GetTensorElementType"); goto done; }
    switch (type) {
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT:
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_DOUBLE:
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_INT8:
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_UINT8:
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_INT16:
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_UINT16:
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_INT32:
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_UINT32:
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_INT64:
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_UINT64:
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_BOOL:
        break;
    default:
        fprintf(stderr, "iris: ORT output %zu has unsupported element type %d\n", index, (int)type);
        goto done;
    }

    status = ort->GetDimensionsCount(info, &ndim);
    if (status) { onnx_fail(ort, status, "GetDimensionsCount"); goto done; }
    if (ndim > (size_t)INT32_MAX) {
        fprintf(stderr, "iris: ORT output %zu has too many dimensions\n", index);
        goto done;
    }
    shape = malloc(sizeof(int64_t) * (ndim ? ndim : 1));
    if (!shape) {
        fprintf(stderr, "iris: ORT Run: out of memory for output shape\n");
        goto done;
    }
    status = ort->GetDimensions(info, shape, ndim);
    if (status) { onnx_fail(ort, status, "GetDimensions"); goto done; }
    for (size_t d = 0; d < ndim; ++d) {
        if (shape[d] < 0) {
            fprintf(stderr, "iris: ORT output %zu has unresolved dimension %zu\n", index, d);
            goto done;
        }
    }

    status = ort->GetTensorMutableData((OrtValue*)value, &data);
    if (status) { onnx_fail(ort, status, "GetTensorMutableData"); goto done; }

    t = iris_tensor_alloc((int32_t)ndim, shape);
    if (!t) goto done;
    n = t->numel;
    if (n > 0 && !data) {
        fprintf(stderr, "iris: ORT output %zu has no data\n", index);
        iris_tensor_free(t);
        goto done;
    }

#define IRIS_ONNX_CONVERT(ctype)                                   \
    for (int64_t i = 0; i < n; ++i)                                \
        t->data[i] = (float)((const ctype*)data)[i];               \
    break
    switch (type) {
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT:
        if (n > 0) memcpy(t->data, data, sizeof(float) * (size_t)n);
        break;
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_DOUBLE: IRIS_ONNX_CONVERT(double);
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_INT8:   IRIS_ONNX_CONVERT(int8_t);
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_UINT8:  IRIS_ONNX_CONVERT(uint8_t);
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_INT16:  IRIS_ONNX_CONVERT(int16_t);
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_UINT16: IRIS_ONNX_CONVERT(uint16_t);
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_INT32:  IRIS_ONNX_CONVERT(int32_t);
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_UINT32: IRIS_ONNX_CONVERT(uint32_t);
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_INT64:  IRIS_ONNX_CONVERT(int64_t);
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_UINT64: IRIS_ONNX_CONVERT(uint64_t);
    case ONNX_TENSOR_ELEMENT_DATA_TYPE_BOOL:
        // ORT stores bool as one byte per element.
        for (int64_t i = 0; i < n; ++i)
            t->data[i] = ((const uint8_t*)data)[i] ? 1.0f : 0.0f;
        break;
    default:
        break; // rejected above
    }
#undef IRIS_ONNX_CONVERT

    *out = t;
    rc = 0;

done:
    if (info) ort->ReleaseTensorTypeAndShapeInfo(info);
    free(shape);
    return rc;
}

int iris_onnx_session_run(void* session, IrisTensor** inputs, size_t n_inputs, IrisTensor*** outputs, size_t* n_outputs) {
    if (outputs) *outputs = NULL;
    if (n_outputs) *n_outputs = 0;
    if (!session || (!inputs && n_inputs) || !outputs || !n_outputs) {
        fprintf(stderr, "iris: ORT Run error: invalid arguments\n");
        return -1;
    }
    const OrtApi* ort = iris_ort_api();
    if (!ort) return -1;
    ONNXModel* m = (ONNXModel*)session;

    char** input_names = NULL;
    char** output_names = NULL;
    OrtValue** input_tensors = NULL;
    OrtValue** output_values = NULL;
    IrisTensor** results = NULL;
    OrtMemoryInfo* mem_info = NULL;
    OrtStatus* status = NULL;
    size_t num_input_nodes = 0;
    size_t num_output_nodes = 0;
    int rc = -1;

    status = ort->SessionGetInputCount(m->session, &num_input_nodes);
    if (status) { onnx_fail(ort, status, "SessionGetInputCount"); goto cleanup; }
    status = ort->SessionGetOutputCount(m->session, &num_output_nodes);
    if (status) { onnx_fail(ort, status, "SessionGetOutputCount"); goto cleanup; }

    if (n_inputs > num_input_nodes) {
        fprintf(stderr, "iris: ORT Run error: model takes %zu inputs, got %zu\n", num_input_nodes, n_inputs);
        goto cleanup;
    }
    for (size_t i = 0; i < n_inputs; ++i) {
        const IrisTensor* it = inputs[i];
        if (!it || it->ndim < 0 || it->numel < 0 || (it->ndim > 0 && !it->shape) ||
            (it->numel > 0 && !it->data)) {
            fprintf(stderr, "iris: ORT Run error: input %zu is not a valid tensor\n", i);
            goto cleanup;
        }
    }

    // Zeroed so the cleanup path can release whatever was acquired.
    input_names = calloc(num_input_nodes ? num_input_nodes : 1, sizeof(char*));
    output_names = calloc(num_output_nodes ? num_output_nodes : 1, sizeof(char*));
    input_tensors = calloc(n_inputs ? n_inputs : 1, sizeof(OrtValue*));
    output_values = calloc(num_output_nodes ? num_output_nodes : 1, sizeof(OrtValue*));
    results = calloc(num_output_nodes ? num_output_nodes : 1, sizeof(IrisTensor*));
    if (!input_names || !output_names || !input_tensors || !output_values || !results) {
        fprintf(stderr, "iris: ORT Run error: out of memory\n");
        goto cleanup;
    }

    for (size_t i = 0; i < num_input_nodes; ++i) {
        status = ort->SessionGetInputName(m->session, i, m->allocator, &input_names[i]);
        if (status) { onnx_fail(ort, status, "SessionGetInputName"); goto cleanup; }
    }
    for (size_t i = 0; i < num_output_nodes; ++i) {
        status = ort->SessionGetOutputName(m->session, i, m->allocator, &output_names[i]);
        if (status) { onnx_fail(ort, status, "SessionGetOutputName"); goto cleanup; }
    }

    status = ort->CreateCpuMemoryInfo(OrtArenaAllocator, OrtMemTypeDefault, &mem_info);
    if (status) { onnx_fail(ort, status, "CreateCpuMemoryInfo"); goto cleanup; }
    for (size_t i = 0; i < n_inputs; ++i) {
        IrisTensor* it = inputs[i];
        status = ort->CreateTensorWithDataAsOrtValue(mem_info, it->data, sizeof(float) * (size_t)it->numel,
                                                     it->shape, (size_t)it->ndim,
                                                     ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT, &input_tensors[i]);
        if (status) { onnx_fail(ort, status, "CreateTensorWithDataAsOrtValue"); goto cleanup; }
    }

    status = ort->Run(m->session, NULL, (const char* const*)input_names,
                      (const OrtValue* const*)input_tensors, n_inputs,
                      (const char* const*)output_names, num_output_nodes, output_values);
    if (status) { onnx_fail(ort, status, "Run"); goto cleanup; }

    for (size_t i = 0; i < num_output_nodes; ++i) {
        if (onnx_copy_output(ort, output_values[i], i, &results[i]) != 0) goto cleanup;
    }

    *outputs = results;
    *n_outputs = num_output_nodes;
    results = NULL; // ownership moved to the caller
    rc = 0;

cleanup:
    if (results) {
        for (size_t i = 0; i < num_output_nodes; ++i) iris_tensor_free(results[i]);
        free(results);
    }
    if (output_values) {
        for (size_t i = 0; i < num_output_nodes; ++i)
            if (output_values[i]) ort->ReleaseValue(output_values[i]);
        free(output_values);
    }
    if (input_tensors) {
        for (size_t i = 0; i < n_inputs; ++i)
            if (input_tensors[i]) ort->ReleaseValue(input_tensors[i]);
        free(input_tensors);
    }
    if (mem_info) ort->ReleaseMemoryInfo(mem_info);
    if (input_names) {
        for (size_t i = 0; i < num_input_nodes; ++i) onnx_allocator_free(ort, m->allocator, input_names[i]);
        free(input_names);
    }
    if (output_names) {
        for (size_t i = 0; i < num_output_nodes; ++i) onnx_allocator_free(ort, m->allocator, output_names[i]);
        free(output_names);
    }
    return rc;
}

void iris_onnx_session_free(void* session) {
    if (!session) return;
    ONNXModel* m = (ONNXModel*)session;
    const OrtApi* ort = iris_ort_api();
    if (ort) {
        if (m->session) ort->ReleaseSession(m->session);
        if (m->sess_opts) ort->ReleaseSessionOptions(m->sess_opts);
        if (m->env) ort->ReleaseEnv(m->env);
    }
    free(m);
}

int64_t iris_onnx_get_input_count(int64_t session) {
    if (!session) return 0;
    const OrtApi* ort = iris_ort_api();
    if (!ort) return 0;
    ONNXModel* m = (ONNXModel*)(intptr_t)session;
    size_t count = 0;
    OrtStatus* status = ort->SessionGetInputCount(m->session, &count);
    if (status) { ort->ReleaseStatus(status); return 0; }
    return (int64_t)count;
}

int64_t iris_onnx_get_output_count(int64_t session) {
    if (!session) return 0;
    const OrtApi* ort = iris_ort_api();
    if (!ort) return 0;
    ONNXModel* m = (ONNXModel*)(intptr_t)session;
    size_t count = 0;
    OrtStatus* status = ort->SessionGetOutputCount(m->session, &count);
    if (status) { ort->ReleaseStatus(status); return 0; }
    return (int64_t)count;
}

// Copy an ORT-allocated name into the IRIS allocator and give ORT's copy back.
static const char* onnx_take_name(const OrtApi* ort, ONNXModel* m, char* name) {
    if (!name) return "";
    size_t n = strlen(name) + 1;
    char* copy = iris_alloc_bytes(n);
    memcpy(copy, name, n);
    onnx_allocator_free(ort, m->allocator, name);
    return copy;
}

const char* iris_onnx_get_input_name(int64_t session, int64_t idx) {
    if (!session || idx < 0) return "";
    const OrtApi* ort = iris_ort_api();
    if (!ort) return "";
    ONNXModel* m = (ONNXModel*)(intptr_t)session;
    char* name = NULL;
    OrtStatus* status = ort->SessionGetInputName(m->session, (size_t)idx, m->allocator, &name);
    if (status) { ort->ReleaseStatus(status); return ""; }
    return onnx_take_name(ort, m, name);
}

const char* iris_onnx_get_output_name(int64_t session, int64_t idx) {
    if (!session || idx < 0) return "";
    const OrtApi* ort = iris_ort_api();
    if (!ort) return "";
    ONNXModel* m = (ONNXModel*)(intptr_t)session;
    char* name = NULL;
    OrtStatus* status = ort->SessionGetOutputName(m->session, (size_t)idx, m->allocator, &name);
    if (status) { ort->ReleaseStatus(status); return ""; }
    return onnx_take_name(ort, m, name);
}

/* The former "#else" branch — stub definitions used when ONNX_RUNTIME_ENABLED
 * was not set at build time — is gone. There is no longer a build-time switch:
 * these functions are always compiled, and iris_ort_api() reports the missing
 * library at the point of use instead. */
