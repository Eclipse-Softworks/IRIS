//! Shared dynamic runtime exposing IRIS governed evolution (`std.evolve`) to
//! standalone compiled IRIS binaries over a narrow C ABI.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use iris::evolution::audit::{read_verified_records, EvolutionAuditLog};
use iris::evolution::constitution::CompiledConstitution;
use iris::evolution::manifest::ProgramManifest;
use iris::evolution::program::{
    ProgramCoordinator, ProgramPolicy, ProgramPromotionReceipt, Scenario,
};
use iris::evolution::{compile_candidate, sha256_hex, EvolutionError, TrustedConstitution};
use serde_json::{json, Value};

struct HostEntry {
    coordinator: ProgramCoordinator,
    constitution: TrustedConstitution,
    compiled_constitution: Option<CompiledConstitution>,
    scenarios: Vec<Scenario>,
    audit: EvolutionAuditLog,
    promotions: Vec<ProgramPromotionReceipt>,
    upgrades: usize,
}

static NEXT_ID: AtomicI64 = AtomicI64::new(1);
static HOSTS: OnceLock<Mutex<HashMap<i64, Arc<Mutex<HostEntry>>>>> = OnceLock::new();

fn hosts() -> &'static Mutex<HashMap<i64, Arc<Mutex<HostEntry>>>> {
    HOSTS.get_or_init(|| Mutex::new(HashMap::new()))
}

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
    let manifest_str = cstr(manifest_json);
    let baseline_str = cstr(baseline_source);
    let constitution_str = cstr(constitution_text);
    let scenarios_str = cstr(scenarios_json);
    let audit_str = cstr(audit_path);

    let manifest = match serde_json::from_str::<ProgramManifest>(manifest_str) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[iris_evolve_host] open failed (manifest JSON): {e}");
            return -1;
        }
    };
    let baseline = match compile_candidate(baseline_str, "evolve_baseline") {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[iris_evolve_host] open failed (baseline compile): {e}");
            return -1;
        }
    };
    let scenarios = match serde_json::from_str::<Vec<Scenario>>(scenarios_str) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[iris_evolve_host] open failed (scenarios JSON): {e}");
            return -1;
        }
    };
    let audit = match EvolutionAuditLog::open(Path::new(audit_str)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[iris_evolve_host] open failed (audit open): {e}");
            return -1;
        }
    };
    let policy = ProgramPolicy::default();
    let coordinator = match ProgramCoordinator::new(policy, manifest) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[iris_evolve_host] open failed (coordinator): {e}");
            return -1;
        }
    };
    if let Err(e) = coordinator.install_baseline(baseline) {
        eprintln!("[iris_evolve_host] open failed (install baseline): {e}");
        return -1;
    }
    let compiled_constitution = if constitution_str.contains("def check(") {
        let digest = sha256_hex(constitution_str.as_bytes());
        match CompiledConstitution::from_source(constitution_str.as_bytes(), &digest, false) {
            Ok(cc) => Some(cc),
            Err(e) => {
                eprintln!("[iris_evolve_host] open failed (constitution compile): {e}");
                return -1;
            }
        }
    } else {
        None
    };
    let entry = HostEntry {
        coordinator,
        constitution: TrustedConstitution::pinned(constitution_str.as_bytes().to_vec()),
        compiled_constitution,
        scenarios,
        audit,
        promotions: Vec::new(),
        upgrades: 0,
    };
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    hosts()
        .lock()
        .unwrap()
        .insert(id, Arc::new(Mutex::new(entry)));
    id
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
    let gw = cstr(gateway);
    let inp = cstr(input_json);
    let Some(entry) = hosts().lock().unwrap().get(&id).cloned() else {
        return into_cstr(json!({"ok": false, "error": "invalid evolve handle"}).to_string());
    };
    let input = if inp.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str::<Value>(inp).unwrap_or_else(|_| Value::String(inp.to_owned()))
    };
    let guard = entry.lock().unwrap();
    let out = match guard.coordinator.call(gw, &input) {
        Ok((gen, res)) => {
            if let Some(cc) = &guard.compiled_constitution {
                if !cc.allows(gw, &input, &res, false).unwrap_or(false) {
                    return into_cstr(
                        json!({"ok": false, "generation": gen, "error": "live safety constitution violation"})
                            .to_string(),
                    );
                }
            }
            json!({"ok": true, "generation": gen, "output": res}).to_string()
        }
        Err(e) => json!({"ok": false, "error": e.to_string()}).to_string(),
    };
    into_cstr(out)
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
    let cand = cstr(candidate_source);
    let Some(entry) = hosts().lock().unwrap().get(&id).cloned() else {
        return into_cstr(
            json!({"promoted": false, "gate": "handle", "detail": "invalid evolve handle"})
                .to_string(),
        );
    };
    let mut guard = entry.lock().unwrap();
    guard.upgrades += 1;
    let mod_name = format!("evolve_cand_{}", guard.upgrades);
    let module = match compile_candidate(cand, &mod_name) {
        Ok(m) => m,
        Err(e) => {
            return into_cstr(
                json!({"promoted": false, "gate": "compile", "detail": e.to_string()}).to_string(),
            );
        }
    };
    let HostEntry {
        coordinator,
        constitution,
        compiled_constitution,
        scenarios,
        audit,
        promotions,
        ..
    } = &mut *guard;
    let compiled_ref = compiled_constitution.as_ref();
    let out = match coordinator.evaluate_and_promote(
        cand,
        module,
        scenarios,
        constitution,
        |step, output| {
            compiled_ref
                .map(|cc| {
                    cc.allows(&step.gateway, &step.input, output, false)
                        .unwrap_or(false)
                })
                .unwrap_or(true)
        },
        Some(audit),
    ) {
        Ok(receipt) => {
            let gen = receipt.swap.generation;
            promotions.push(receipt);
            json!({"promoted": true, "generation": gen}).to_string()
        }
        Err(err) => {
            let gate = match &err {
                EvolutionError::Gate { gate, .. } => gate.name(),
                EvolutionError::Compile(_) => "compile",
                _ => "runtime",
            };
            json!({"promoted": false, "gate": gate, "detail": err.to_string()}).to_string()
        }
    };
    into_cstr(out)
}

/// Goes back to the version before the last promotion. Returns JSON to free with
/// `iris_evolve_host_free_str`.
///
/// # Safety
///
/// Takes no pointer: any `id` may be given.
#[no_mangle]
pub unsafe extern "C" fn iris_evolve_host_rollback(id: i64) -> *mut c_char {
    let Some(entry) = hosts().lock().unwrap().get(&id).cloned() else {
        return into_cstr(
            json!({"rolled_back": false, "error": "invalid evolve handle"}).to_string(),
        );
    };
    let mut guard = entry.lock().unwrap();
    let Some(receipt) = guard.promotions.pop() else {
        return into_cstr(
            json!({"rolled_back": false, "error": "no promotion to roll back"}).to_string(),
        );
    };
    let out = match guard.coordinator.rollback_carrying_state(&receipt) {
        Ok((gen, handoff)) => {
            json!({"rolled_back": true, "generation": gen, "carried": handoff.carried}).to_string()
        }
        Err(e) => {
            guard.promotions.push(receipt);
            json!({"rolled_back": false, "error": e.to_string()}).to_string()
        }
    };
    into_cstr(out)
}

/// The generation that is running, or -1 for a handle that is not open.
///
/// # Safety
///
/// Takes no pointer: any `id` may be given.
#[no_mangle]
pub unsafe extern "C" fn iris_evolve_host_generation(id: i64) -> i64 {
    let Some(entry) = hosts().lock().unwrap().get(&id).cloned() else {
        return -1;
    };
    let gen = entry
        .lock()
        .unwrap()
        .coordinator
        .lease()
        .map(|l| l.generation() as i64)
        .unwrap_or(-1);
    gen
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
    let path_str = cstr(audit_path);
    let out = match read_verified_records(Path::new(path_str)) {
        Ok(recs) => {
            let head = recs.last().map(|r| r.hash.as_str()).unwrap_or("");
            json!({"ok": true, "count": recs.len(), "head_hash": head}).to_string()
        }
        Err(e) => json!({"ok": false, "error": e.to_string()}).to_string(),
    };
    into_cstr(out)
}

/// Closes a host. Returns 0, or -1 for a handle that is not open.
///
/// # Safety
///
/// Takes no pointer: any `id` may be given.
#[no_mangle]
pub unsafe extern "C" fn iris_evolve_host_close(id: i64) -> i64 {
    if hosts().lock().unwrap().remove(&id).is_some() {
        0
    } else {
        -1
    }
}
