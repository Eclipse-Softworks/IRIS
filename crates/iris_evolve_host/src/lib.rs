//! Shared dynamic runtime exposing IRIS governed evolution (`std.evolve`) to
//! standalone compiled IRIS binaries over a narrow C ABI.

use std::ffi::{CStr, CString};
use std::os::raw::c_char;

use iris::evolution::host;

unsafe fn cstr(ptr: *const c_char) -> &'static str {
    if ptr.is_null() {
        return "";
    }
    CStr::from_ptr(ptr).to_str().unwrap_or("")
}

fn into_cstr(s: String) -> *mut c_char {
    CString::new(s)
        .unwrap_or_else(|_| CString::new("{\"ok\":false,\"error\":\"interior nul byte\"}").unwrap())
        .into_raw()
}

/// Frees a text that a function of this library returned.
///
/// # Safety
///
/// `ptr` is null, or came from this library and was not freed before.
#[no_mangle]
pub unsafe extern "C" fn iris_evolve_host_free_str(ptr: *mut c_char) {
    if !ptr.is_null() {
        drop(CString::from_raw(ptr));
    }
}

/// Opens a host for a program and its rules. Returns its handle, or -1.
///
/// # Safety
///
/// Each text argument is null, or points to text that ends with a nul byte and stays
/// valid during the call.
#[no_mangle]
pub unsafe extern "C" fn iris_evolve_host_open(
    manifest_json: *const c_char,
    baseline_source: *const c_char,
    constitution_text: *const c_char,
    scenarios_json: *const c_char,
    audit_path: *const c_char,
) -> i64 {
    host::open(
        cstr(manifest_json),
        cstr(baseline_source),
        cstr(constitution_text),
        cstr(scenarios_json),
        cstr(audit_path),
    )
}

/// Calls a gateway of the program with a JSON input. Returns JSON to free with
/// `iris_evolve_host_free_str`.
///
/// # Safety
///
/// Each text argument is null, or points to text that ends with a nul byte and stays
/// valid during the call.
#[no_mangle]
pub unsafe extern "C" fn iris_evolve_host_call(
    id: i64,
    gateway: *const c_char,
    input_json: *const c_char,
) -> *mut c_char {
    into_cstr(host::call(id, cstr(gateway), cstr(input_json)))
}

/// Puts a new version of the program through the gates. Returns JSON to free with
/// `iris_evolve_host_free_str`.
///
/// # Safety
///
/// Each text argument is null, or points to text that ends with a nul byte and stays
/// valid during the call.
#[no_mangle]
pub unsafe extern "C" fn iris_evolve_host_propose(
    id: i64,
    candidate_source: *const c_char,
) -> *mut c_char {
    into_cstr(host::propose(id, cstr(candidate_source)))
}

/// Goes back to the version before the last promotion. Returns JSON to free with
/// `iris_evolve_host_free_str`.
///
/// # Safety
///
/// Takes no pointer: any `id` may be given.
#[no_mangle]
pub unsafe extern "C" fn iris_evolve_host_rollback(id: i64) -> *mut c_char {
    into_cstr(host::rollback(id))
}

/// The generation that is running, or -1 for a handle that is not open.
///
/// # Safety
///
/// Takes no pointer: any `id` may be given.
#[no_mangle]
pub unsafe extern "C" fn iris_evolve_host_generation(id: i64) -> i64 {
    host::generation(id)
}

/// Checks the hash chain of an audit file. Returns JSON to free with
/// `iris_evolve_host_free_str`.
///
/// # Safety
///
/// Each text argument is null, or points to text that ends with a nul byte and stays
/// valid during the call.
#[no_mangle]
pub unsafe extern "C" fn iris_evolve_host_audit_verify(audit_path: *const c_char) -> *mut c_char {
    into_cstr(host::audit_verify(cstr(audit_path)))
}

/// Closes a host. Returns 0, or -1 for a handle that is not open.
///
/// # Safety
///
/// Takes no pointer: any `id` may be given.
#[no_mangle]
pub unsafe extern "C" fn iris_evolve_host_close(id: i64) -> i64 {
    host::close(id)
}

/// Gives a host its judge. Returns JSON to free with
/// `iris_evolve_host_free_str`.
///
/// # Safety
///
/// Each text argument is null, or points to text that ends with a nul byte and stays
/// valid during the call.
#[no_mangle]
pub unsafe extern "C" fn iris_evolve_host_judge(
    id: i64,
    judge_source: *const c_char,
    trials: i64,
) -> *mut c_char {
    into_cstr(host::judge(id, cstr(judge_source), trials))
}

/// Takes the cost of a piece of work done by the running version. Returns JSON
/// to free with `iris_evolve_host_free_str`.
///
/// # Safety
///
/// Takes no pointer: any `id` may be given.
#[no_mangle]
pub unsafe extern "C" fn iris_evolve_host_report(id: i64, cost: f64) -> *mut c_char {
    into_cstr(host::report(id, cost))
}
