# ML Backends

IRIS supports three external inference backends: **ONNX Runtime**, **TensorFlow**
and **LibTorch**. As of the runtime-loading change, none of them is required at
build time, and none is linked into your binary.

## How they are resolved

| Backend | Mechanism | What you need at build time | What you need at run time |
|---|---|---|---|
| ONNX Runtime | `dlopen` on first use | nothing | `onnxruntime.dll` / `libonnxruntime.so` on the library path |
| TensorFlow | `dlopen` on first use | nothing | `tensorflow.dll` / `libtensorflow.so` on the library path |
| LibTorch | C-ABI plugin, `dlopen`ed | nothing | `iris_torch_plugin` + LibTorch on the library path |

What works with each of them, natively and in the interpreter:

| Library | What works | Limits |
|---|---|---|
| ONNX Runtime | Several inputs and outputs, numeric results of any type, use from several threads | Inputs are 32-bit floats; CPU only |
| TensorFlow | SavedModels with variables, several inputs and outputs by name, use from several threads | Inputs are 32-bit floats; only the signature `serving_default`, or else the first one |
| LibTorch | TorchScript models, several inputs and outputs, training by gradient descent on the mean squared error | The plugin has to be compiled once against your LibTorch; training uses the first output and the first target |

A program loads a model, gives it the numbers row by row with their shape, and gets the same back:

```iris
bring std.ml

def main() -> i64 {
    val model = onnx_load("model.onnx")
    val input = tensor_pair([1.0, 2.0, 3.0, 4.0, 5.0, 6.0], [2, 3]) // 2 rows of 3
    val output = onnx_run(model, input)
    println(to_str(output)) // without data or shape, the run has failed
    onnx_free(model)
    return 0
}
```

If a backend is missing, the corresponding IRIS functions fail with a clear
message at the point of use. Programs that never call into ML are unaffected —
they do not reference the libraries at all.

This replaces the old scheme, where `-DONNX_RUNTIME_ENABLED` and friends were set
at compile time and `-lonnxruntime` was passed at link time. That approach had two
problems: `iris_runtime.o` differed depending on which SDKs happened to be
installed on the build machine (so no single object could be shipped, which forced
every user to have a C compiler), and a binary built with ONNX enabled refused to
start without `onnxruntime.dll` even if it never touched ML.

`IRIS_NATIVE_ML_BACKENDS` is obsolete and ignored.

## ONNX Runtime

Install ONNX Runtime and make sure the shared library is findable. `iris setup ml`
puts it into `~/.iris/sdks/onnxruntime/lib`, where IRIS looks first. Otherwise:

- **Windows** — `onnxruntime.dll` next to your binary, in a folder of `PATH`, or in
  `C:\onnxruntime\lib\`, in this order. Windows 11 has an old ONNX Runtime of its own
  (1.17 on the computer this was tested on). IRIS uses that one only when it finds no
  other, and it cannot read models in newer file formats. A copy from `PATH` or `C:\`
  must belong to you or to an administrator, because every user of a computer may create
  folders in `C:\`. The window library (`iris_ui_host`) looks in the same places. It also
  takes a path from `IRIS_ORT_DLL`, and looks into Python's packages.
- **Linux** — `libonnxruntime.so` on `LD_LIBRARY_PATH` or in `/usr/local/lib`.
- **macOS** — `libonnxruntime.dylib` on `DYLD_LIBRARY_PATH`, `/usr/local/lib`, or
  `/opt/homebrew/lib`.

IRIS negotiates the ORT API version downward at load time, so a library older than
the one IRIS was built against still works provided it exposes the functions IRIS
uses. The old statically linked path could not do this.

IRIS turns off ONNX Runtime's usage telemetry when it opens a model. Where ONNX
Runtime cannot upload telemetry, as with 1.32 on Linux, it otherwise keeps an
event in memory for each model opened and each failed run. Set
`IRIS_ONNX_TELEMETRY=1` to keep ONNX Runtime's own default.

The three backends run the same in the interpreter (`IRIS_FORCE_INTERP=1`) as
in native code. A tensor whose shape does not match its values, alone or in a
batch, gives an empty result (NaN for a training step) without calling the
backend. A single number is a tensor whose shape is an empty list.

## TensorFlow

Install the TensorFlow **C** library (`libtensorflow`) and make it findable, as
above, with `tensorflow` in place of `onnxruntime` in the folder names. IRIS
resolves roughly twenty `TF_*` entry points; if any are missing it reports a
version mismatch rather than crashing.

IRIS runs the signature `serving_default` of a SavedModel, or else the first one
by name. `tf_run_multi` takes the inputs and gives the outputs **in the order of
their names** in that signature, because the file keeps them in no order. A call
with another number of inputs is refused, and the message lists the names. Inputs
are 32-bit floats. Outputs may be floats, integers or booleans.

## LibTorch

LibTorch exposes a **C++** API. Mangled symbols and C++ ABI details make it
impractical to `dlopen` directly, so it is handled differently: `pytorch_shim.cpp`
(whose entry points are already `extern "C"`) is compiled into a small standalone
library that links LibTorch, and the IRIS runtime loads *that*.

Call `iris::codegen::build::build_torch_plugin(libtorch_dir, output_dir)` from
Rust with the LibTorch SDK and Clang available. Passing `None` for the first
argument selects the SDK in `LIBTORCH_DIR`. The builder produces one library
for the host platform.

- `iris_torch_plugin.dll` (Windows)
- `libiris_torch_plugin.so` (Linux)
- `libiris_torch_plugin.dylib` (macOS)

The plugin runs models with layers such as dropout switched off, and switches them
on for `pytorch_train_step`. A training target must have the shape of the model's
first output; LibTorch alone would stretch it to fit.

Place the plugin and its dependencies on the library search path. The runtime
resolves `iris_pytorch_load`, `iris_pytorch_run`, `iris_pytorch_free`, and
`iris_pytorch_train_step`. When the plugin exports `iris_pytorch_set_allocator`,
the runtime registers its tensor allocator before inference. This lets the
runtime own the returned tensors across the shared library boundary.

## Testing with the real libraries

`tests/ml_libraries.rs` runs models in all three libraries, natively and in the
interpreter, and compares the answers with ones worked out by hand. The tests are
left out of a normal `cargo test`. When you ask for them, a missing library fails
them; nothing is skipped.

```powershell
cargo test --test ml_libraries -- --ignored
```

| Library | Where the test looks, after `$IRIS_HOME\sdks` and `~\.iris\sdks` | Tested with |
|---|---|---|
| ONNX Runtime | `C:\onnxruntime\lib` | 1.26.0 |
| TensorFlow C library | `C:\tensorflow\lib` | 2.18.1 |
| LibTorch, with its `include` folder | `LIBTORCH_DIR`, `C:\libtorch` | 2.1.0, CPU |

LibTorch also needs Clang and, on Windows, the MSVC build tools: the test builds the
plugin and a small C++ program that writes the TorchScript models. These versions were
tested on Windows. On Linux only the ONNX tests run, on GitHub, with ONNX Runtime 1.32.0.
On macOS nothing has been run with these libraries. On both, the tests look in
`/usr/local/lib` last. No test measures speed or uses a GPU.

To run the tests of one library only, give the start of their names, for example
`cargo test --test ml_libraries -- --ignored tensorflow`.

## When something does not work

- **"ONNX Runtime not found":** the library is in none of the places above. Run
  `iris setup ml`, or put it into one of them.
- **A model does not load on Windows, although ONNX Runtime does:** the message says
  `Current ORT Version is: 1.17`. That is the old copy of Windows 11. Install a current one.
- **"LibTorch plugin (iris_torch_plugin) not found":** build the plugin once, and put it on
  the library search path together with the libraries of LibTorch.

## The files

| File | Purpose |
|---|---|
| `src/runtime/iris_ml_dynload.h` | Finds and loads ONNX Runtime and TensorFlow |
| `src/runtime/onnx_shim.c`, `tf_shim.c` | Turn IRIS tensors into the library's and back |
| `src/runtime/pytorch_shim.cpp` | The LibTorch plugin |
| `src/runtime_bindings.rs` | The same calls for the interpreter |

## Vendored headers

`src/runtime/vendor/onnxruntime_c_api.h` is vendored (MIT, Microsoft) so the ONNX
shim can be compiled with no SDK present. It supplies ABI layout only and creates
no link-time dependency. The TensorFlow C ABI is declared by hand in
`src/runtime/iris_ml_dynload.h`. See `src/runtime/vendor/README.md` for details
and local modifications.
