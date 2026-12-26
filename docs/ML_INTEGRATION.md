# IRIS ML Integration Guide

> ⚠️ **ARCHITECTURAL UPDATE & DEPRECATION NOTICE**
>
> **Compile-time SDK linking (`IRIS_NATIVE_ML_BACKENDS=1`, `cargo clean && cargo build`) is DEPRECATED and OBSOLETE.**
>
> IRIS has migrated to a **dynamic runtime loading (`dlopen`/`LoadLibrary`)** architecture (see [`docs/ml-backends.md`](ml-backends.md) and [`src/runtime/iris_ml_dynload.h`](../src/runtime/iris_ml_dynload.h)):
> - **Zero compile-time SDK requirement**: IRIS does not require external ML SDKs to build, and does not link against external ML libraries at compile time.
> - **Lazy dynamic resolution**: Shared libraries (`onnxruntime.dll`/`libonnxruntime.so`, `tensorflow.dll`/`libtensorflow.so`, or the `iris_torch_plugin` shared library) are discovered and loaded at runtime on first use via `dlopen`/`LoadLibrary`.
> - **Self-contained binaries**: Programs that do not use ML backends never load external ML shared libraries. If an ML library is missing when an ML function is called, IRIS returns a graceful runtime error rather than crashing or failing at start.
> - `IRIS_NATIVE_ML_BACKENDS` is obsolete and ignored by the build system.

This guide explains how to set up and test ONNX Runtime, LibTorch, and TensorFlow integration with IRIS.

## Architecture Overview

```
IRIS Source Code
    ↓
Stdlib Module: std.ml
    ↓
Native IRIS runtime bridge (`iris_mlrt_*` wrappers)
    ↓
Dynamic ML Loader (src/runtime/iris_ml_dynload.h / dlopen / LoadLibrary)
    ↓
C/C++ Shim Layer (src/runtime/onnx_shim.c, tf_shim.c, iris_torch_plugin)
    ↓
Shared Libraries at Runtime (onnxruntime.dll/.so, tensorflow.dll/.so, iris_torch_plugin)
```

### Data Flow

- **IRIS Tensors**: Represented as lists of f64 values + shape list
- **IrisTensor (C struct)**: `float* data, int64_t* shape, int32_t ndim, int64_t numel`
- **Native Tensors**: Framework-specific (OrtValue, torch::Tensor, TfTensor)

## Setting the libraries up

[ML backends](ml-backends.md) says where each library goes on Windows, Linux and macOS,
how to build the LibTorch plugin, and which versions were tested. In short:

- **ONNX Runtime**: run `iris setup ml`, or put your own copy in `C:\onnxruntime\lib`, on
  `PATH`, or on `LD_LIBRARY_PATH`.
- **TensorFlow**: the C library `libtensorflow`, in the same way.
- **LibTorch**: the C++ package, and a plugin that is compiled against it once.

IRIS itself does not have to be rebuilt.

## Testing with the real libraries

```bash
cargo test --test ml_libraries -- --ignored
```

These tests run models in all three libraries, natively and in the interpreter. A
missing library fails its tests. The models are part of the repository or are made by the
tests; Python is not needed.

## Testing End-to-End Model Execution

### Test a Simple ONNX Model

```rust
#[test]
fn test_onnx_add_model() {
    unsafe {
        // Load model
        let session = iris_onnx_session_create(CString::new("fixtures/add_const.onnx").unwrap().as_ptr());
        
        // Create input [2, 3] with values [1,2,3,4,5,6]
        let input_shape = [2i64, 3i64];
        let input = iris_tensor_alloc(2, input_shape.as_ptr());
        let data = vec![1.0f32, 2.0, 3.0, 4.0, 5.0, 6.0];
        std::ptr::copy_nonoverlapping(data.as_ptr(), (*input).data, 6);
        
        // Run inference
        let mut inputs = vec![input];
        let mut outputs: *mut *mut IrisTensor = std::ptr::null_mut();
        let mut n_outputs = 0;
        
        let rc = iris_onnx_session_run(session, inputs.as_mut_ptr(), 1, &mut outputs, &mut n_outputs);
        
        if rc == 0 {
            // Success! Output should be [3,4,5,6,7,8]
            let output_data = std::slice::from_raw_parts((*(*outputs)).data, 6);
            assert_eq!(output_data, &[3.0, 4.0, 5.0, 6.0, 7.0, 8.0]);
        }
        
        // Cleanup
        iris_tensor_free(input);
        iris_tensor_free(*outputs);
        iris_onnx_session_free(session);
    }
}
```

### Using ML from IRIS Code

```iris
bring std.ml

def main() -> i64 {
    val model = onnx_load("model.onnx")
    // The numbers row by row, and the shape: 2 rows of 3.
    val input = tensor_pair([1.0, 2.0, 3.0, 4.0, 5.0, 6.0], [2, 3])
    val output = onnx_run(model, input)
    // Without data or shape, the run has failed.
    println(to_str(output))
    onnx_free(model);
    0
}
```

## Troubleshooting

### "ONNX Runtime not found"

`onnxruntime.dll` (Windows) or `libonnxruntime.so` (Linux) is in none of the places that
[ML backends](ml-backends.md) lists. Run `iris setup ml`, or put it into one of them.

### A model does not load on Windows, although ONNX Runtime does

Windows 11 has an old ONNX Runtime of its own, which IRIS uses when it finds no other.
It says `Current ORT Version is: 1.17` and refuses newer models. Install a current one.

### "LibTorch plugin (iris_torch_plugin) not found"

The plugin has to be built once and placed on the library search path, together with
the libraries of LibTorch. See [LibTorch](ml-backends.md#libtorch).

## Platform-Specific Notes

### Windows Specifics

- Shared library: `onnxruntime.dll`, `tensorflow.dll`, `iris_torch_plugin.dll`.
- Place libraries in the executable directory or on `PATH`.

### Linux Specifics

- Shared library: `libonnxruntime.so`, `libtensorflow.so`, `libiris_torch_plugin.so`.
- Set `LD_LIBRARY_PATH` if libraries are in a custom directory:
  ```bash
  export LD_LIBRARY_PATH=/opt/onnxruntime/lib:$LD_LIBRARY_PATH
  ```

### macOS Specifics

- Shared library: `libonnxruntime.dylib`, `libtensorflow.dylib`, `libiris_torch_plugin.dylib`.
- Set `DYLD_LIBRARY_PATH` if needed:
  ```bash
  export DYLD_LIBRARY_PATH=/opt/onnxruntime/lib:$DYLD_LIBRARY_PATH
  ```

## Runtime Dynamic Loading Architecture

Unlike early prototype versions that attempted compile-time static linking:

1. **SDK-Independent Runtime Object**: The precompiled `iris_runtime.o` contains no compile-time SDK dependencies.
2. **Lazy Dynamic Binding**: Entry points are dynamically bound via `dlopen`/`LoadLibrary` in `src/runtime/iris_ml_dynload.h` only when ML functions are invoked.
3. **API Downward Negotiation**: IRIS negotiates API versions downward at load time so older shared libraries remain compatible.
4. **Obsolete Flags**: `IRIS_NATIVE_ML_BACKENDS` is deprecated, obsolete, and ignored.

## Next Steps

1. Obtain external shared libraries (e.g. `onnxruntime.dll` / `libonnxruntime.so`)
2. Ensure they are placed on your system library search path
3. Run the tests: `cargo test --test ml_libraries -- --ignored`

For questions or issues, check the build output logs in `target/debug/build/iris-*/output/`.
