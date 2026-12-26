# Models and programs for tests/ml_libraries.rs

Run them with the libraries installed as docs/ml-backends.md describes:
`cargo test --test ml_libraries -- --ignored`

| Files | Origin |
|---|---|
| `tensorflow/*` | TensorFlow 2.18.1, `tensorflow/cc/saved_model/testdata`, unchanged. Copyright The TensorFlow Authors, Apache License 2.0 |
| `torch/make_models.cpp` | Ours. The test compiles it with LibTorch, and it writes the TorchScript models |
| `net.iris`, `net_weights.json` | Ours. The test turns them into an ONNX model with the IRIS compiler |

`typed`, `words` and `dangling` for TensorFlow are written by the test itself.
The pose network is the one of `projects/target_takedown`.
