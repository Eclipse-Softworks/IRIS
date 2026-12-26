//! Models run by the real ONNX Runtime, TensorFlow and LibTorch, natively and
//! in the interpreter, against answers worked out by hand.
//!
//! The libraries are large and not part of a checkout, so these tests run only
//! when asked for:
//!
//! ```text
//! cargo test --test ml_libraries -- --ignored
//! ```
//!
//! A missing library then fails its tests; nothing is skipped. Where to put the
//! libraries is described in docs/ml-backends.md.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use iris::codegen::build::{build_torch_plugin, compile_with_libtorch};
use iris::proto::{encode_message_field, encode_string_field, encode_varint_field};

const EXE: &str = std::env::consts::EXE_SUFFIX;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// The `lib` folder of an installed library, looked for where IRIS looks.
fn library(sdk: &str, name: &str) -> PathBuf {
    let file = format!(
        "{}{name}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let mut places = Vec::new();
    if let Some(iris) = std::env::var_os("IRIS_HOME") {
        places.push(Path::new(&iris).join("sdks").join(sdk));
    }
    if let Some(home) = std::env::var_os(home) {
        places.push(Path::new(&home).join(".iris/sdks").join(sdk));
    }
    if let (true, Some(dir)) = (sdk == "libtorch", std::env::var_os("LIBTORCH_DIR")) {
        places.push(dir.into());
    }
    places.push(if cfg!(windows) {
        Path::new(r"C:\").join(sdk)
    } else {
        "/usr/local".into()
    });
    places
        .iter()
        .map(|place| place.join("lib"))
        .find(|lib| lib.join(&file).is_file())
        .unwrap_or_else(|| {
            panic!("{file} is not installed; looked in the lib folder of {places:?}. See docs/ml-backends.md")
        })
}

fn onnx() -> PathBuf {
    library("onnxruntime", "onnxruntime")
}

fn tensorflow() -> PathBuf {
    library("tensorflow", "tensorflow")
}

/// A folder of its own for one test, removed when it passed.
struct Work(PathBuf);

impl Work {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("iris-ml-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Work(dir)
    }

    fn add(&self, source: impl AsRef<Path>, name: &str) {
        let (source, to) = (source.as_ref(), self.0.join(name));
        if source.is_dir() {
            std::fs::create_dir_all(&to).unwrap();
            for entry in std::fs::read_dir(source).unwrap() {
                let entry = entry.unwrap();
                let inner = format!("{name}/{}", entry.file_name().to_str().unwrap());
                self.add(entry.path(), &inner);
            }
        } else {
            std::fs::copy(source, &to).unwrap_or_else(|e| panic!("{}: {e}", source.display()));
        }
    }

    /// Run a program in this folder on both backends at once. It has to
    /// succeed, end with `passed`, and leave no allocation behind.
    fn run(&self, program: &str, libraries: &[PathBuf], passed: &str) {
        let mut paths = libraries.to_vec();
        let variable = match std::env::consts::OS {
            "windows" => "PATH",
            "macos" => "DYLD_LIBRARY_PATH",
            _ => "LD_LIBRARY_PATH",
        };
        if let Some(old) = std::env::var_os(variable) {
            paths.extend(std::env::split_paths(&old));
        }
        let paths = std::env::join_paths(paths).unwrap();
        let children = [("0", "native"), ("1", "interpreter")].map(|(interpreter, backend)| {
            let child = Command::new(env!("CARGO_BIN_EXE_iris"))
                .current_dir(&self.0)
                .env(variable, &paths)
                .env("IRIS_FORCE_INTERP", interpreter)
                .env("IRIS_LEAK_CHECK", "1")
                .env("IRIS_NATIVE_TIMEOUT", "300")
                .env("TF_CPP_MIN_LOG_LEVEL", "2")
                .args(["--max-steps", "1000000000", "--emit", "eval"])
                .arg(fixture(program))
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            (backend, child)
        });
        for (backend, child) in children {
            let out = child.wait_with_output().unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            // ONNX Runtime prints this when it is asked for a version it does not have.
            assert!(
                out.status.success()
                    && stdout.contains(passed)
                    && !stderr.contains("requested API version"),
                "{program}, {backend}: {}\n{stdout}\n{stderr}",
                out.status,
            );
        }
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

// ---- ONNX Runtime ----------------------------------------------------------

#[test]
#[ignore = "needs ONNX Runtime: docs/ml-backends.md"]
fn onnx_runs_models_in_the_current_file_format() {
    let work = Work::new("onnx");
    for graph in ["identity.onnx", "add_const.onnx", "matmul.onnx"] {
        // Windows brings an ONNX Runtime that reads versions up to 9.
        assert_eq!(std::fs::read(fixture(graph)).unwrap()[..2], [8, 13]);
        work.add(fixture(graph), graph);
    }
    work.add(fixture("identity.onnx"), "modèle_模型.onnx");
    work.run("ml/onnx_basics.iris", &[onnx()], "ONNX basics passed");
    work.run(
        "stdlib_onnx.iris",
        &[onnx()],
        "ONNX identity, addition and matrix product passed",
    );
}

/// The copy that Windows 11 brings is older than the header IRIS is built with.
#[cfg(windows)]
#[test]
#[ignore = "needs the ONNX Runtime of Windows 11"]
fn onnx_works_quietly_with_the_old_copy_of_windows() {
    let work = Work::new("onnx-windows");
    work.add(r"C:\Windows\System32\onnxruntime.dll", "onnxruntime.dll");
    work.add(fixture("identity.onnx"), "identity.onnx");
    let mut model = std::fs::read(fixture("identity.onnx")).unwrap();
    assert_eq!(model[..2], [8, 13]);
    model[1] = 8; // the version of the file format
    std::fs::write(work.0.join("old_format.onnx"), model).unwrap();
    let own = [work.0.clone()];
    work.run("ml/onnx_old_library.iris", &own, "old ONNX Runtime passed");
}

#[test]
#[ignore = "needs ONNX Runtime: docs/ml-backends.md"]
fn onnx_agrees_with_a_network_iris_wrote() {
    let work = Work::new("export");
    let out = Command::new(env!("CARGO_BIN_EXE_iris"))
        .arg("--weights")
        .arg(fixture("ml/net_weights.json"))
        .args(["--emit", "onnx-binary", "-o"])
        .arg(work.0.join("net.onnx"))
        .arg(fixture("ml/net.iris"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    work.run(
        "ml/onnx_from_iris.iris",
        &[onnx()],
        "ONNX model written by IRIS passed",
    );
}

#[test]
#[ignore = "needs ONNX Runtime: docs/ml-backends.md"]
fn onnx_runs_the_pose_network() {
    let work = Work::new("pose");
    let model = "../../projects/target_takedown/models/yolov8n-pose.onnx";
    work.add(fixture(model), "pose.onnx");
    work.run("ml/onnx_pose.iris", &[onnx()], "ONNX pose network passed");
}

// ---- TensorFlow ------------------------------------------------------------

const FLOAT: u64 = 1;
const DOUBLE: u64 = 2;
const INT64: u64 = 9;

/// A node of a TensorFlow graph; `types` are its attributes that hold a type.
fn node(name: &str, op: &str, inputs: &[&str], types: &[(&str, u64)]) -> Vec<u8> {
    let mut node = encode_string_field(1, name);
    node.extend(encode_string_field(2, op));
    for input in inputs {
        node.extend(encode_string_field(3, input));
    }
    for (key, value) in types {
        node.extend(entry(5, key, &encode_varint_field(6, *value)));
    }
    encode_message_field(1, &node)
}

/// An entry of a protobuf map from names to messages.
fn entry(field: u32, key: &str, value: &[u8]) -> Vec<u8> {
    let mut entry = encode_string_field(1, key);
    entry.extend(encode_message_field(2, value));
    encode_message_field(field, &entry)
}

/// Write a SavedModel without variables. `inputs` and `outputs` pair a name of
/// the signature with a tensor of the graph.
fn saved_model(dir: &Path, nodes: &[Vec<u8>], inputs: &[(&str, &str)], outputs: &[(&str, &str)]) {
    let mut signature = Vec::new();
    for (field, ports) in [(1, inputs), (2, outputs)] {
        for (name, tensor) in ports {
            signature.extend(entry(field, name, &encode_string_field(1, tensor)));
        }
    }
    let mut meta = encode_message_field(1, &encode_string_field(4, "serve"));
    meta.extend(encode_message_field(2, &nodes.concat()));
    meta.extend(entry(5, "serving_default", &signature));
    let mut model = encode_varint_field(1, 1);
    model.extend(encode_message_field(2, &meta));
    std::fs::create_dir(dir).unwrap();
    std::fs::write(dir.join("saved_model.pb"), model).unwrap();
}

#[test]
#[ignore = "needs TensorFlow: docs/ml-backends.md"]
fn tensorflow_runs_its_own_sample_models() {
    let work = Work::new("tf");
    for model in ["half_plus_two", "half_plus_two_v2", "vars", "x_plus_y"] {
        work.add(fixture("ml/tensorflow").join(model), model);
    }
    work.run(
        "ml/tensorflow_models.iris",
        &[tensorflow()],
        "TensorFlow models passed",
    );
    // A graph that names no inputs or outputs.
    std::fs::create_dir(work.0.join("double")).unwrap();
    work.add(fixture("double_saved_model.pb"), "double/saved_model.pb");
    work.run(
        "stdlib_tensorflow.iris",
        &[tensorflow()],
        "TensorFlow double passed",
    );
}

#[test]
#[ignore = "needs TensorFlow: docs/ml-backends.md"]
fn tensorflow_orders_inputs_and_converts_number_types() {
    let work = Work::new("tf-types");
    let input = |name| node(name, "Placeholder", &[], &[("dtype", FLOAT)]);
    let cast = |name, to| node(name, "Cast", &["sub"], &[("SrcT", FLOAT), ("DstT", to)]);
    saved_model(
        &work.0.join("typed"),
        &[
            input("second"),
            input("first"),
            node("sub", "Sub", &["first", "second"], &[("T", FLOAT)]),
            node("more", "Greater", &["first", "second"], &[("T", FLOAT)]),
            cast("int", INT64),
            cast("double", DOUBLE),
        ],
        &[("zeta", "second:0"), ("alpha", "first:0")],
        &[
            ("wide", "double:0"),
            ("greater", "more:0"),
            ("whole", "int:0"),
            ("difference", "sub:0"),
        ],
    );
    saved_model(
        &work.0.join("words"),
        &[
            input("x"),
            node("text", "AsString", &["x"], &[("T", FLOAT)]),
        ],
        &[("x", "x:0")],
        &[("text", "text:0")],
    );
    saved_model(
        &work.0.join("dangling"),
        &[input("x"), node("y", "Identity", &["x"], &[("T", FLOAT)])],
        &[("x", "x:0")],
        &[("y", "gone:0")],
    );
    work.run(
        "ml/tensorflow_types.iris",
        &[tensorflow()],
        "TensorFlow number types passed",
    );
}

// ---- LibTorch --------------------------------------------------------------

/// The LibTorch libraries, the plugin built against them, and the folder with
/// the models LibTorch wrote. All made once, for every test here.
fn torch() -> &'static ([PathBuf; 2], PathBuf) {
    static MADE: OnceLock<([PathBuf; 2], PathBuf)> = OnceLock::new();
    MADE.get_or_init(|| {
        let lib = library("libtorch", "torch_cpu");
        let sdk = lib.parent().unwrap();
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("ml-torch");
        std::fs::create_dir_all(&dir).unwrap();
        let maker = dir.join(format!("make_models{EXE}"));
        std::thread::scope(|s| {
            s.spawn(|| build_torch_plugin(Some(sdk), &dir).expect("build the LibTorch plugin"));
            let source = fixture("ml/torch/make_models.cpp");
            compile_with_libtorch(sdk, &source, &maker, &[]).expect("build the model maker");
        });
        let mut paths = vec![lib.clone()];
        let variable = if cfg!(windows) {
            "PATH"
        } else {
            "LD_LIBRARY_PATH"
        };
        if let Some(old) = std::env::var_os(variable) {
            paths.extend(std::env::split_paths(&old));
        }
        let made = Command::new(&maker)
            .env(variable, std::env::join_paths(paths).unwrap())
            .arg(&dir)
            .status()
            .unwrap();
        assert!(made.success(), "LibTorch could not write the models");
        ([dir.clone(), lib], dir)
    })
}

#[test]
#[ignore = "needs LibTorch: docs/ml-backends.md"]
fn torch_runs_models_with_several_inputs_and_dropout() {
    let (libraries, models) = torch();
    let work = Work::new("torch");
    work.add(models.join("mixed.pt"), "mixed.pt");
    work.add(models.join("mixed.pt"), "modèle_模型.pt");
    work.add(models.join("dropout.pt"), "dropout.pt");
    work.run("ml/torch_models.iris", libraries, "LibTorch models passed");
}

#[test]
#[ignore = "needs LibTorch: docs/ml-backends.md"]
fn torch_training_matches_gradients_worked_out_by_hand() {
    let (libraries, models) = torch();
    let work = Work::new("train");
    work.add(models.join("net.pt"), "net.pt");
    work.add(fixture("model.pt"), "model.pt");
    work.run(
        "ml/torch_training.iris",
        libraries,
        "LibTorch training passed",
    );
    work.run(
        "stdlib_torch.iris",
        libraries,
        "TorchScript inference and SGD passed",
    );
}

// ---- All of them -----------------------------------------------------------

#[test]
#[ignore = "needs ONNX Runtime, TensorFlow and LibTorch: docs/ml-backends.md"]
fn all_three_libraries_work_in_one_program() {
    let (torch, _) = torch();
    let work = Work::new("together");
    work.add(fixture("add_const.onnx"), "add_const.onnx");
    work.add(fixture("ml/tensorflow/half_plus_two"), "half_plus_two");
    work.add(fixture("model.pt"), "model.pt");
    let libraries = [torch[0].clone(), torch[1].clone(), onnx(), tensorflow()];
    work.run(
        "ml/together.iris",
        &libraries,
        "three libraries in one program passed",
    );
}
