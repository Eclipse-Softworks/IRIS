//! Integration test for `iris build --shared`: verifies building a C-ABI
//! shared library, loading it dynamically with `libloading`, calling scalar,
//! string, and list helpers, and catching IRIS runtime traps cleanly via
//! `iris_shared_last_error()`.

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::PathBuf;
use std::process::Command;

const SAMPLE_SRC: &str = r#"
pub def shlib_add(a: i64, b: i64) -> i64 {
    return a + b
}

pub def shlib_greet(name: str) -> str {
    return concat("hello, ", name)
}

pub def shlib_sum_f64(xs: list<f64>) -> f64 {
    var acc = 0.0
    val n = list_len(xs)
    for i in 0..n {
        acc = acc + list_get(xs, i)
    }
    return acc
}

pub def shlib_checked_div(a: i64, b: i64) -> i64 {
    return a / b
}

def main() -> i64 {
    assert(shlib_add(2, 40) == 42)
    return 0
}
"#;

/// Compile `source` to a shared library in a folder of its own.
fn build(name: &str, source: &str) -> (PathBuf, PathBuf) {
    let tmp = std::env::temp_dir().join(format!("iris_shlib_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&tmp).expect("create temp dir");
    let iris_path: PathBuf = tmp.join("sample.iris");
    std::fs::write(&iris_path, source).expect("write sample.iris");

    let lib_ext = if cfg!(target_os = "windows") {
        "dll"
    } else if cfg!(target_os = "macos") {
        "dylib"
    } else {
        "so"
    };
    let lib_path: PathBuf = tmp.join(format!("sample.{lib_ext}"));

    let out = Command::new(env!("CARGO_BIN_EXE_iris"))
        .args(["--strict-ownership", "build", "--shared", "-o"])
        .arg(&lib_path)
        .arg(&iris_path)
        .output()
        .expect("run iris build --shared");
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "iris build --shared failed:\n{combined}"
    );
    assert!(
        lib_path.is_file(),
        "shared library not created at {lib_path:?}"
    );
    (tmp, lib_path)
}

/// Python's `ctypes` lets its threads call at the same time.
#[test]
fn host_threads_may_call_at_the_same_time() {
    let source = r#"
pub def shlib_words(from: i64, n: i64) -> str {
    var s = ""
    for i in from..from + n { s = s + to_str(i) + "," }
    return s
}
"#;
    let (tmp, lib_path) = build("threads", source);
    unsafe {
        let lib = libloading::Library::new(&lib_path).expect("load the library");
        let words: libloading::Symbol<unsafe extern "C" fn(i64, i64) -> *mut c_char> =
            lib.get(b"shlib_words").expect("words symbol");
        let free_str: libloading::Symbol<unsafe extern "C" fn(*mut c_char)> =
            lib.get(b"iris_shared_free_str").expect("free symbol");
        std::thread::scope(|scope| {
            for worker in 0..8i64 {
                let (words, free_str) = (&words, &free_str);
                scope.spawn(move || {
                    let from = worker * 1000;
                    let want: String = (from..from + 50).map(|i| format!("{i},")).collect();
                    for _ in 0..2000 {
                        let got = words(from, 50);
                        assert_eq!(CStr::from_ptr(got).to_str(), Ok(want.as_str()));
                        free_str(got);
                    }
                });
            }
        });
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn build_shared_library_and_call_via_c_abi() {
    let (tmp, lib_path) = build("abi", SAMPLE_SRC);
    unsafe {
        let lib = libloading::Library::new(&lib_path).expect("load compiled IRIS shared library");

        let abi_ver: libloading::Symbol<unsafe extern "C" fn() -> i64> = lib
            .get(b"iris_shared_abi_version")
            .expect("abi_version symbol");
        assert_eq!(abi_ver(), 1);

        let add_fn: libloading::Symbol<unsafe extern "C" fn(i64, i64) -> i64> =
            lib.get(b"shlib_add").expect("shlib_add symbol");
        assert_eq!(add_fn(19, 23), 42);

        let greet_fn: libloading::Symbol<unsafe extern "C" fn(*const c_char) -> *mut c_char> =
            lib.get(b"shlib_greet").expect("shlib_greet symbol");
        let free_str: libloading::Symbol<unsafe extern "C" fn(*mut c_char)> = lib
            .get(b"iris_shared_free_str")
            .expect("iris_shared_free_str symbol");
        let arg = CString::new("iris").unwrap();
        let raw_s = greet_fn(arg.as_ptr());
        assert!(!raw_s.is_null());
        assert_eq!(CStr::from_ptr(raw_s).to_str().unwrap(), "hello, iris");
        free_str(raw_s);

        let list_from_f64: libloading::Symbol<
            unsafe extern "C" fn(*const f64, i64) -> *mut c_void,
        > = lib
            .get(b"iris_shared_list_from_f64")
            .expect("list_from_f64 symbol");
        let release_list: libloading::Symbol<unsafe extern "C" fn(*mut c_void)> = lib
            .get(b"iris_shared_release_list")
            .expect("release_list symbol");
        let sum_fn: libloading::Symbol<unsafe extern "C" fn(*mut c_void) -> f64> =
            lib.get(b"shlib_sum_f64").expect("shlib_sum_f64 symbol");
        let values = [1.5_f64, 2.5, 6.0];
        let lp = list_from_f64(values.as_ptr(), values.len() as i64);
        assert!(!lp.is_null());
        assert!((sum_fn(lp) - 10.0).abs() < 1e-12);
        release_list(lp);

        let div_fn: libloading::Symbol<unsafe extern "C" fn(i64, i64) -> i64> = lib
            .get(b"shlib_checked_div")
            .expect("shlib_checked_div symbol");
        let last_err: libloading::Symbol<unsafe extern "C" fn() -> *const c_char> = lib
            .get(b"iris_shared_last_error")
            .expect("last_error symbol");
        let clear_err: libloading::Symbol<unsafe extern "C" fn()> = lib
            .get(b"iris_shared_clear_error")
            .expect("clear_err symbol");

        assert_eq!(div_fn(20, 4), 5);
        assert!(CStr::from_ptr(last_err()).to_str().unwrap().is_empty());

        assert_eq!(div_fn(20, 0), 0);
        let msg = CStr::from_ptr(last_err()).to_str().unwrap();
        assert!(
            msg.contains("E0402"),
            "expected E0402 trap message, got: {msg}"
        );
        clear_err();
        assert!(CStr::from_ptr(last_err()).to_str().unwrap().is_empty());
    }

    let _ = std::fs::remove_dir_all(&tmp);
}
