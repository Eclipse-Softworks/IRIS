#ifdef _WIN32
#define NOMINMAX
#define IRIS_TORCH_API extern "C" __declspec(dllexport)
#else
#define IRIS_TORCH_API extern "C"
#endif
#include "iris_runtime.h"
#include <limits>
#include <stdio.h>

#if defined(LIBTORCH_ENABLED)
#include <torch/script.h>
#include <fstream>
#include <vector>
#ifdef _WIN32
#include <windows.h>
#endif

struct PyTorchModel {
    std::shared_ptr<torch::jit::script::Module> module;
};

// Tensor storage belongs to the calling IRIS runtime. A separately linked
// plugin cannot resolve a private executable symbol on Windows.
using TensorAlloc = IrisTensor* (*)(int32_t, const int64_t*);
static TensorAlloc allocate_tensor = nullptr;

IRIS_TORCH_API void iris_pytorch_set_allocator(TensorAlloc allocate) {
    allocate_tensor = allocate;
}

IRIS_TORCH_API void* iris_pytorch_load(const char* model_path) {
    if (!model_path) return NULL;
#ifdef _WIN32
    // An IRIS path is UTF-8.
    int length = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, model_path, -1, NULL, 0);
    std::vector<wchar_t> path(length > 0 ? length : 1);
    MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, model_path, -1, path.data(), length);
    std::ifstream file(path.data(), std::ios::binary);
#else
    std::ifstream file(model_path, std::ios::binary);
#endif
    if (!file) return NULL;

    try {
        auto module = std::make_shared<torch::jit::script::Module>(torch::jit::load(file));
        // A model saved while it was being trained still drops values at
        // random. Only a training step should do that.
        module->eval();
        PyTorchModel* m = new PyTorchModel();
        m->module = module;
        return (void*)m;
    } catch (const std::exception& e) {
        fprintf(stderr, "iris: libtorch load error: %s\n", e.what());
        return NULL;
    }
}

static torch::Tensor iris_tensor_to_torch(IrisTensor* t) {
    // Create a CPU tensor from IrisTensor data (copies)
    std::vector<int64_t> sizes(t->ndim);
    for (int i = 0; i < t->ndim; ++i) sizes[i] = (int64_t)t->shape[i];
    auto options = torch::TensorOptions().dtype(c10::ScalarType::Float).device(c10::Device(c10::DeviceType::CPU));
    return torch::from_blob(t->data, sizes, options).clone(); // clone to own memory
}

// `t` holds 32-bit floats in memory, row after row.
static IrisTensor* torch_to_iris_tensor(const torch::Tensor& t) {
    int ndim = t.dim();
    IrisTensor* out = allocate_tensor((int32_t)ndim, t.sizes().data());
    // copy data
    float* src = (float*)t.data_ptr();
    for (int64_t i = 0; i < out->numel; ++i) {
        out->data[i] = src[i];
    }
    return out;
}

IRIS_TORCH_API int iris_pytorch_run(void* model, IrisTensor** inputs, size_t n_inputs, IrisTensor*** outputs, size_t* n_outputs) {
    if (!model || !allocate_tensor) return -1;
    PyTorchModel* m = (PyTorchModel*)model;
    try {
        torch::NoGradGuard no_grad;
        std::vector<torch::jit::IValue> args;
        for (size_t i = 0; i < n_inputs; ++i) {
            args.push_back(iris_tensor_to_torch(inputs[i]));
        }
        auto result = m->module->forward(args);
        std::vector<torch::Tensor> outs;
        if (result.isTensor()) {
            outs.push_back(result.toTensor());
        } else if (result.isTuple()) {
            auto tup = result.toTuple();
            for (const auto& v : tup->elements()) {
                if (v.isTensor()) outs.push_back(v.toTensor());
            }
        }
        if (outs.empty()) return -1;
        // Every conversion comes first: one that throws leaves nothing behind.
        for (auto& out : outs) out = out.to(at::kCPU, at::kFloat).contiguous();
        *outputs = (IrisTensor**)calloc(outs.size(), sizeof(IrisTensor*));
        if (!*outputs) return -1;
        *n_outputs = outs.size();
        for (size_t i = 0; i < *n_outputs; ++i) {
            (*outputs)[i] = torch_to_iris_tensor(outs[i]);
        }
        return 0;
    } catch (const std::exception& e) {
        fprintf(stderr, "iris: libtorch run error: %s\n", e.what());
        return -1;
    }
}

IRIS_TORCH_API double iris_pytorch_train_step(void* model, IrisTensor** inputs, size_t n_inputs, IrisTensor** targets, size_t n_targets, double lr) {
    if (!model || n_inputs == 0 || n_targets == 0) return std::numeric_limits<double>::quiet_NaN();
    PyTorchModel* m = (PyTorchModel*)model;
    struct Training {
        torch::jit::script::Module& module;
        explicit Training(torch::jit::script::Module& of) : module(of) { module.train(); }
        ~Training() { module.eval(); }
    };
    try {
        Training training(*m->module);
        std::vector<torch::jit::IValue> args;
        for (size_t i = 0; i < n_inputs; ++i) {
            args.push_back(iris_tensor_to_torch(inputs[i]));
        }

        auto out_val = m->module->forward(args);
        torch::Tensor out_tensor;
        if (out_val.isTensor()) {
            out_tensor = out_val.toTensor();
        } else if (out_val.isTuple()) {
            auto tup = out_val.toTuple();
            if (!tup->elements().empty() && tup->elements()[0].isTensor()) {
                out_tensor = tup->elements()[0].toTensor();
            }
        }
        if (!out_tensor.defined()) {
            fprintf(stderr, "iris: train_step forward pass did not return a valid tensor\n");
            return std::numeric_limits<double>::quiet_NaN();
        }

        auto target_tensor = iris_tensor_to_torch(targets[0]);
        // LibTorch would stretch a target of another shape to fit, and train
        // towards something else.
        if (!out_tensor.sizes().equals(target_tensor.sizes())) {
            fprintf(stderr, "iris: train_step target has a different shape from the model's output\n");
            return std::numeric_limits<double>::quiet_NaN();
        }
        auto loss = torch::mse_loss(out_tensor, target_tensor);
        loss.backward();

        for (auto param : m->module->parameters()) {
            if (param.requires_grad() && param.grad().defined()) {
                param.data().sub_(param.grad().data() * lr);
                param.grad().zero_();
            }
        }

        return (double)loss.item<float>();
    } catch (const std::exception& e) {
        fprintf(stderr, "iris: libtorch train_step error: %s\n", e.what());
        return std::numeric_limits<double>::quiet_NaN();
    }
}

IRIS_TORCH_API void iris_pytorch_free(void* model) {
    if (!model) return;
    PyTorchModel* m = (PyTorchModel*)model;
    delete m;
}

#else

extern "C" void* iris_pytorch_load(const char* model_path) {
    (void)model_path; fprintf(stderr, "iris: libtorch support not enabled at build time\n"); return NULL;
}
extern "C" int iris_pytorch_run(void* model, IrisTensor** inputs, size_t n_inputs, IrisTensor*** outputs, size_t* n_outputs) {
    (void)model;(void)inputs;(void)n_inputs;(void)outputs;(void)n_outputs; fprintf(stderr, "iris: libtorch support not enabled at build time\n"); return -1;
}
extern "C" double iris_pytorch_train_step(void* model, IrisTensor** inputs, size_t n_inputs, IrisTensor** targets, size_t n_targets, double lr) {
    (void)model; (void)inputs; (void)n_inputs; (void)targets; (void)n_targets; (void)lr;
    fprintf(stderr, "iris: libtorch support not enabled at build time\n");
    return std::numeric_limits<double>::quiet_NaN();
}
extern "C" void iris_pytorch_free(void* model) { (void)model; }

#endif

