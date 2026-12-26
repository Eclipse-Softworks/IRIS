#include "iris_runtime.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef _WIN32
#include <windows.h>
#else
#include <sys/stat.h>
#endif

// TensorFlow is resolved lazily at runtime (dlopen/LoadLibrary) rather than
// linked. iris_ml_dynload.h declares the TF C ABI and routes the TF_* spellings
// below through function pointers filled in by iris_tf_available(). Nothing here
// creates a link-time dependency on the TensorFlow SDK.
#include "iris_ml_dynload.h"

// One input or output of a model: its name in the model's signature, and the
// operation of the graph that takes or gives it.
typedef struct TFPort { char* name; TF_Output at; } TFPort;
typedef struct TFPorts { TFPort* items; size_t len; } TFPorts;

typedef struct TFModel {
    TF_Graph* graph;
    TF_Session* session;
    TFPorts inputs;
    TFPorts outputs;
} TFModel;

static void deallocator_noop(void* data, size_t len, void* arg) {
    (void)data; (void)len; (void)arg;
}

/* ---- The part of a MetaGraphDef message that names inputs and outputs ---- */

typedef struct PbBytes { const uint8_t* p; const uint8_t* end; } PbBytes;

static int pb_varint(PbBytes* r, uint64_t* out) {
    uint64_t value = 0;
    for (int shift = 0; shift < 64 && r->p < r->end; shift += 7) {
        uint8_t byte = *r->p++;
        value |= (uint64_t)(byte & 127) << shift;
        if (!(byte & 128)) { *out = value; return 1; }
    }
    r->p = r->end;
    return 0;
}

/* The next field: its number, and its bytes when it is a string or a message.
 * 0 at the end and for bytes that are not a message. */
static int pb_field(PbBytes* r, uint64_t* number, PbBytes* body) {
    uint64_t key, n = 0;
    if (r->p >= r->end || !pb_varint(r, &key)) return 0;
    *number = key >> 3;
    body->p = body->end = r->p;
    switch (key & 7) {
    case 0: return pb_varint(r, &n);
    case 1: n = 8; break;
    case 2: if (!pb_varint(r, &n)) return 0; break;
    case 5: n = 4; break;
    default: return 0;
    }
    if (n > (uint64_t)(r->end - r->p)) return 0;
    body->p = r->p;
    r->p += n;
    body->end = r->p;
    return 1;
}

static char* copy_text(const void* text, size_t n) {
    char* out = malloc(n + 1);
    if (!out) return NULL;
    if (n) memcpy(out, text, n);
    out[n] = '\0';
    return out;
}

static char* pb_text(PbBytes text) {
    return copy_text(text.p, (size_t)(text.end - text.p));
}

/* A map entry: a message with the key in field 1 and the value in field 2. */
static char* pb_entry(PbBytes entry, PbBytes* value) {
    PbBytes key = {entry.p, entry.p}, body;
    uint64_t number;
    value->p = value->end = entry.p;
    while (pb_field(&entry, &number, &body)) {
        if (number == 1) key = body;
        if (number == 2) *value = body;
    }
    return pb_text(key);
}

static void tf_ports_free(TFPorts* ports) {
    for (size_t i = 0; i < ports->len; ++i) free(ports->items[i].name);
    free(ports->items);
    ports->items = NULL;
    ports->len = 0;
}

/* Add a port in the order of the names. A saved model keeps its inputs in no
 * particular order. Takes `name`; 0 when there is no memory. */
static int tf_ports_add(TFPorts* ports, char* name, TF_Output at) {
    TFPort* grown = name ? realloc(ports->items, sizeof(TFPort) * (ports->len + 1)) : NULL;
    if (!grown) { free(name); return 0; }
    ports->items = grown;
    size_t i = ports->len++;
    for (; i > 0 && strcmp(grown[i - 1].name, name) > 0; --i) grown[i] = grown[i - 1];
    grown[i].name = name;
    grown[i].at = at;
    return 1;
}

/* Add the input or output a signature entry describes: its value is a
 * TensorInfo, whose first field is `operation:output`. */
static int tf_add_port(TF_Graph* graph, PbBytes entry, TFPorts* ports) {
    PbBytes info, body, at = {NULL, NULL};
    uint64_t number;
    char* name = pb_entry(entry, &info);
    while (pb_field(&info, &number, &body)) {
        if (number == 1) at = body;
    }
    char* oper_name = name ? pb_text(at) : NULL;
    if (!oper_name) { free(name); return 0; }
    TF_Output port = {NULL, 0};
    char* colon = strrchr(oper_name, ':');
    if (colon) { *colon = '\0'; port.index = atoi(colon + 1); }
    port.oper = TF_GraphOperationByName(graph, oper_name);
    int known = port.oper && port.index >= 0 && port.index < TF_OperationNumOutputs(port.oper);
    if (!known)
        fprintf(stderr, "iris: TF load error: '%s' is not a plain tensor of the model's graph\n", name);
    free(oper_name);
    if (!known) { free(name); return 0; }
    return tf_ports_add(ports, name, port);
}

/* The inputs and outputs of the model's "serving_default" signature, or else
 * of its first one by name. 1 when found, 0 without a signature, -1 when it
 * does not fit the graph. */
static int tf_signature_ports(TFModel* m, const TF_Buffer* meta) {
    PbBytes r = {meta->data, (const uint8_t*)meta->data + meta->length};
    PbBytes body, value, chosen = {NULL, NULL};
    uint64_t number;
    char* best = NULL;
    if (!meta->data) return 0;
    while (pb_field(&r, &number, &body)) {
        if (number != 5) continue; /* signature_def */
        char* key = pb_entry(body, &value);
        if (!key) break;
        int serving = strcmp(key, "serving_default") == 0;
        int helper = strncmp(key, "__saved_model", 13) == 0;
        if (serving || (!helper && (!best || strcmp(key, best) < 0))) {
            free(best);
            best = key;
            chosen = value;
        } else {
            free(key);
        }
        if (serving) break;
    }
    if (!best) return 0;
    free(best);
    while (pb_field(&chosen, &number, &body)) {
        if (number != 1 && number != 2) continue;
        if (!tf_add_port(m->graph, body, number == 1 ? &m->inputs : &m->outputs)) return -1;
    }
    return m->inputs.len > 0 && m->outputs.len > 0;
}

/* A model without a signature: its last placeholder and last result. */
static int tf_guessed_ports(TFModel* m) {
    TF_Operation* input = NULL;
    TF_Operation* output = NULL;
    TF_Operation* oper;
    size_t pos = 0;
    while ((oper = TF_GraphNextOperation(m->graph, &pos)) != NULL) {
        const char* type = TF_OperationOpType(oper);
        if (strcmp(type, "Placeholder") == 0) input = oper;
        else if (strcmp(type, "Identity") == 0 || strcmp(type, "StatefulPartitionedCall") == 0) output = oper;
    }
    if (!input || !output) return 0;
    TF_Output in = {input, 0}, out = {output, 0};
    return tf_ports_add(&m->inputs, copy_text("input", 5), in) &&
           tf_ports_add(&m->outputs, copy_text("output", 6), out);
}

void* iris_tf_load_saved_model(const char* path) {
    iris_sandbox_require_ffi("tensorflow");
    if (!path) return NULL;
    iris_sandbox_require_fs_read(path);
    if (!iris_tf_available()) return NULL;

#ifdef _WIN32
    /* An IRIS path is UTF-8, as TensorFlow expects it. */
    wchar_t wide[4096];
    if (!MultiByteToWideChar(CP_UTF8, 0, path, -1, wide, 4096)) return NULL;
    DWORD attrs = GetFileAttributesW(wide);
    if (attrs == INVALID_FILE_ATTRIBUTES) {
        return NULL;
    }
#else
    struct stat st;
    if (stat(path, &st) != 0) {
        return NULL;
    }
#endif
    TFModel* m = calloc(1, sizeof(TFModel));
    if (!m) return NULL;
    TF_Status* status = TF_NewStatus();
    TF_SessionOptions* opts = TF_NewSessionOptions();
    TF_Buffer* meta = TF_NewBuffer();
    const char* tags = "serve";
    m->graph = TF_NewGraph();
    m->session = TF_LoadSessionFromSavedModel(opts, NULL, path, &tags, 1, m->graph, meta, status);
    TF_DeleteSessionOptions(opts);
    int ready = 0;
    if (TF_GetCode(status) != TF_OK) {
        fprintf(stderr, "iris: TF load error: %s\n", TF_Message(status));
        m->session = NULL;
    } else {
        int found = tf_signature_ports(m, meta);
        ready = found > 0 || (found == 0 && tf_guessed_ports(m));
        if (!ready && found == 0)
            fprintf(stderr, "iris: TF load error: the model names no input and output\n");
    }
    TF_DeleteBuffer(meta);
    TF_DeleteStatus(status);
    if (!ready) {
        iris_tf_free(m);
        return NULL;
    }
    return m;
}

/* Copy a result into a new IrisTensor (float32), converting numeric element
 * types. NULL, with a message, when there is no such conversion. */
static IrisTensor* tf_copy_output(const TF_Tensor* from, const char* name) {
    TF_DataType type = TF_TensorType(from);
    int ndim = TF_NumDims(from);
    switch (type) {
    case TF_FLOAT: case TF_DOUBLE: case TF_INT8: case TF_UINT8: case TF_INT16: case TF_UINT16:
    case TF_INT32: case TF_UINT32: case TF_INT64: case TF_UINT64: case TF_BOOL:
        break;
    default:
        fprintf(stderr, "iris: TF output '%s' has unsupported element type %d\n", name, type);
        return NULL;
    }
    int64_t* shape = malloc(sizeof(int64_t) * (size_t)(ndim > 0 ? ndim : 1));
    if (!shape) return NULL;
    for (int d = 0; d < ndim; ++d) shape[d] = TF_Dim(from, d);
    IrisTensor* out = iris_tensor_alloc(ndim, shape);
    free(shape);
    if (!out) return NULL;
    const void* data = TF_TensorData(from);

#define IRIS_TF_CONVERT(ctype)                                         \
    for (int64_t i = 0; i < out->numel; ++i)                           \
        out->data[i] = (float)((const ctype*)data)[i];                 \
    break
    switch (type) {
    case TF_FLOAT: IRIS_TF_CONVERT(float);
    case TF_DOUBLE: IRIS_TF_CONVERT(double);
    case TF_INT8: IRIS_TF_CONVERT(int8_t);
    case TF_UINT8: IRIS_TF_CONVERT(uint8_t);
    case TF_INT16: IRIS_TF_CONVERT(int16_t);
    case TF_UINT16: IRIS_TF_CONVERT(uint16_t);
    case TF_INT32: IRIS_TF_CONVERT(int32_t);
    case TF_UINT32: IRIS_TF_CONVERT(uint32_t);
    case TF_INT64: IRIS_TF_CONVERT(int64_t);
    case TF_UINT64: IRIS_TF_CONVERT(uint64_t);
    case TF_BOOL: IRIS_TF_CONVERT(uint8_t);
    }
#undef IRIS_TF_CONVERT
    return out;
}

/* Run the model on its inputs in the order of their names, and give its
 * outputs in the order of theirs. Any number of threads may share a model. */
int iris_tf_run(void* model, IrisTensor** inputs, size_t n_inputs, IrisTensor*** outputs, size_t* n_outputs) {
    if (!model || !inputs) return -1;
    // A non-NULL model can only come from iris_tf_load_saved_model(), which
    // already succeeded — but re-check so a bogus pointer cannot reach a NULL
    // function pointer. The result is cached, so this is a single int compare.
    if (!iris_tf_available()) return -1;
    TFModel* m = (TFModel*)model;
    if (n_inputs != m->inputs.len) {
        fprintf(stderr, "iris: TF run error: the model takes %zu inputs (", m->inputs.len);
        for (size_t i = 0; i < m->inputs.len; ++i)
            fprintf(stderr, "%s%s", i ? ", " : "", m->inputs.items[i].name);
        fprintf(stderr, "), got %zu\n", n_inputs);
        return -1;
    }

    size_t n_out = m->outputs.len;
    TF_Status* status = TF_NewStatus();
    TF_Output* ports = calloc(n_inputs + n_out, sizeof(TF_Output));
    TF_Tensor** values = calloc(n_inputs + n_out, sizeof(TF_Tensor*));
    IrisTensor** results = calloc(n_out, sizeof(IrisTensor*));
    int rc = ports && values && results ? 0 : -1;

    for (size_t i = 0; rc == 0 && i < n_inputs; ++i) {
        IrisTensor* it = inputs[i];
        int64_t* dims = it ? malloc(sizeof(int64_t) * (size_t)(it->ndim > 0 ? it->ndim : 1)) : NULL;
        if (!dims) { rc = -1; break; }
        for (int d = 0; d < it->ndim; ++d) dims[d] = it->shape[d];
        ports[i] = m->inputs.items[i].at;
        values[i] = TF_NewTensor(TF_FLOAT, dims, it->ndim, it->data, sizeof(float) * (size_t)it->numel,
                                 deallocator_noop, NULL);
        free(dims);
        if (!values[i]) {
            fprintf(stderr, "iris: TF run failed: could not create input tensor\n");
            rc = -1;
        }
    }
    if (rc == 0) {
        for (size_t i = 0; i < n_out; ++i) ports[n_inputs + i] = m->outputs.items[i].at;
        TF_SessionRun(m->session, NULL, ports, values, (int)n_inputs, ports + n_inputs, values + n_inputs,
                      (int)n_out, NULL, 0, NULL, status);
        if (TF_GetCode(status) != TF_OK) {
            fprintf(stderr, "iris: TF run error: %s\n", TF_Message(status));
            rc = -1;
        }
    }
    for (size_t i = 0; rc == 0 && i < n_out; ++i) {
        const TF_Tensor* value = values[n_inputs + i];
        results[i] = value ? tf_copy_output(value, m->outputs.items[i].name) : NULL;
        if (!results[i]) rc = -1;
    }

    for (size_t i = 0; values && i < n_inputs + n_out; ++i) {
        if (values[i]) TF_DeleteTensor(values[i]);
    }
    free(values);
    free(ports);
    TF_DeleteStatus(status);
    if (rc != 0) {
        for (size_t i = 0; results && i < n_out; ++i) {
            if (results[i]) iris_tensor_free(results[i]);
        }
        free(results);
        return -1;
    }
    *outputs = results;
    *n_outputs = n_out;
    return 0;
}

void iris_tf_free(void* model) {
    if (!model) return;
    if (!iris_tf_available()) return;
    TFModel* m = (TFModel*)model;
    TF_Status* status = TF_NewStatus();
    if (m->session) TF_CloseSession(m->session, status);
    if (m->session) TF_DeleteSession(m->session, status);
    if (m->graph) TF_DeleteGraph(m->graph);
    TF_DeleteStatus(status);
    tf_ports_free(&m->inputs);
    tf_ports_free(&m->outputs);
    free(m);
}

/* The former "#else" branch — stubs used when TENSORFLOW_ENABLED was not set at
 * build time — is gone. These functions are always compiled now, and
 * iris_tf_available() reports the missing library at the point of use. */

