#!/usr/bin/env python3
"""Download and prepare 192x320 YOLOv8n-pose ONNX model for low-CPU 16:9 human targeting."""

from pathlib import Path
import time
import urllib.request
import numpy as np
import onnx
import onnxruntime as ort

MODEL_DIR = Path(__file__).resolve().parent.parent / "models"
FP32_URL = "https://huggingface.co/Xenova/yolov8n-pose/resolve/main/onnx/model.onnx"
INPUT_H = 192
INPUT_W = 320


def download(url: str, dst: Path) -> None:
    if dst.exists() and dst.stat().st_size > 1_000_000:
        print(f"Using cached {dst.name} ({dst.stat().st_size} bytes)")
        return
    print(f"Downloading {url} -> {dst}...")
    req = urllib.request.Request(url, headers={"User-Agent": "IRIS-TargetTakedown/1.0"})
    with urllib.request.urlopen(req, timeout=60) as resp, open(dst, "wb") as f:
        while True:
            chunk = resp.read(262144)
            if not chunk:
                break
            f.write(chunk)
    print(f"Downloaded {dst.name} ({dst.stat().st_size} bytes)")


def make_anchors_hw(h: int, w: int, strides=(8, 16, 32), offset: float = 0.5):
    anc, strd = [], []
    for s in strides:
        ny, nx = h // s, w // s
        sy = np.arange(ny, dtype=np.float32) + offset
        sx = np.arange(nx, dtype=np.float32) + offset
        gx, gy = np.meshgrid(sx, sy)
        anc.append(np.stack([gx.reshape(-1), gy.reshape(-1)], axis=0))
        strd.append(np.full((1, ny * nx), float(s), dtype=np.float32))
    return np.concatenate(anc, axis=1), np.concatenate(strd, axis=1)


def specialize_input_size(src_path: Path, dst_path: Path, h: int, w: int) -> None:
    model = onnx.load(str(src_path))
    anc_half, strd = make_anchors_hw(h, w, offset=0.5)
    anc_zero, _ = make_anchors_hw(h, w, offset=0.0)
    n_anchors = int(anc_half.shape[1])

    model.graph.input[0].type.tensor_type.shape.dim[2].dim_value = h
    model.graph.input[0].type.tensor_type.shape.dim[3].dim_value = w
    model.graph.output[0].type.tensor_type.shape.dim[2].dim_value = n_anchors

    replacements = {
        "/model.22/dfl/Constant": np.array([1, 4, 16, n_anchors], dtype=np.int64),
        "/model.22/dfl/Constant_1": np.array([1, 4, N if False else n_anchors], dtype=np.int64),
        "/model.22/Constant_13": anc_half.reshape(1, 2, n_anchors),
        "/model.22/Constant_14": anc_half.reshape(1, 2, n_anchors),
        "/model.22/Constant_16": strd.reshape(1, n_anchors),
        "/model.22/Constant_23": anc_zero.reshape(2, n_anchors),
        "/model.22/Constant_24": strd.reshape(1, n_anchors),
    }
    for node in model.graph.node:
        if node.name in replacements:
            tensor = onnx.numpy_helper.from_array(replacements[node.name])
            node.attribute[0].t.CopyFrom(tensor)

    onnx.checker.check_model(model)
    onnx.save(model, str(dst_path))


def benchmark(path: Path, h: int, w: int) -> None:
    opts = ort.SessionOptions()
    opts.graph_optimization_level = ort.GraphOptimizationLevel.ORT_ENABLE_ALL
    opts.intra_op_num_threads = 2
    opts.inter_op_num_threads = 1
    opts.add_session_config_entry("session.intra_op.allow_spinning", "0")
    opts.add_session_config_entry("session.inter_op.allow_spinning", "0")
    sess = ort.InferenceSession(str(path), sess_options=opts, providers=["CPUExecutionProvider"])
    inp = sess.get_inputs()[0]
    out = sess.get_outputs()[0]
    x = np.full((1, 3, h, w), 114.0 / 255.0, dtype=np.float32)
    for _ in range(3):
        y = sess.run([out.name], {inp.name: x})[0]
    t0 = time.perf_counter()
    iters = 12
    for _ in range(iters):
        y = sess.run([out.name], {inp.name: x})[0]
    dt_ms = ((time.perf_counter() - t0) / iters) * 1000.0
    print(f"{path.name}: input={inp.name}{inp.shape} -> output={out.name}{y.shape}, CPU latency={dt_ms:.2f} ms")


def main() -> None:
    MODEL_DIR.mkdir(parents=True, exist_ok=True)
    raw_path = MODEL_DIR / "yolov8n-pose-fp32.onnx"
    final_path = MODEL_DIR / "yolov8n-pose.onnx"
    download(FP32_URL, raw_path)
    specialize_input_size(raw_path, final_path, INPUT_H, INPUT_W)
    benchmark(final_path, INPUT_H, INPUT_W)


if __name__ == "__main__":
    main()
