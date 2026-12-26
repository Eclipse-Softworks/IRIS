# Machine learning libraries: what is there and how it is tested

IRIS programs run models with ONNX Runtime, TensorFlow and LibTorch through `std.ml`.
None of them is needed to build IRIS or a program; each is loaded when a program first
uses it. [ML backends](ml-backends.md) describes the setup, and
[the integration guide](ML_INTEGRATION.md) the way from an IRIS call to the library.

| Library | What works | Limits |
|---|---|---|
| ONNX Runtime | Several inputs and outputs, numeric results of any type, use from several threads | Inputs are 32-bit floats; CPU only |
| TensorFlow | SavedModels with variables, several inputs and outputs by name, use from several threads | Inputs are 32-bit floats; only the signature `serving_default`, or else the first one |
| LibTorch | TorchScript models, several inputs and outputs, training by gradient descent on the mean squared error | The plugin has to be compiled once against your LibTorch; training uses the first output and the first target |

`tests/ml_libraries.rs` checks each row on both backends against answers worked out by
hand, and all three libraries in one program. It passed on Windows on 2026-12-25 with
ONNX Runtime 1.26.0, TensorFlow 2.18.1 and LibTorch 2.1.0. On Linux only the ONNX tests
are set up to run, in CI; on macOS nothing has been run with these libraries. No test
measures speed or uses a GPU.

| File | Purpose |
|---|---|
| `src/runtime/iris_ml_dynload.h` | Finds and loads ONNX Runtime and TensorFlow |
| `src/runtime/onnx_shim.c`, `tf_shim.c` | Turn IRIS tensors into the library's and back |
| `src/runtime/pytorch_shim.cpp` | The LibTorch plugin |
| `src/runtime_bindings.rs` | The same calls for the interpreter |
