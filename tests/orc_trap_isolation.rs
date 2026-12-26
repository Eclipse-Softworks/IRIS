//! Phase 2.1: Recoverable runtime traps across the LLVM ORC JIT boundary.
//!
//! Verifies that in-process ORC JIT calls turn C runtime traps (`panic`,
//! division by zero, out-of-bounds indexing, `unwrap(none)`) into
//! `CodegenError::RuntimeTrap` instead of aborting the host process, and that
//! `iris evolve-serve` catches live traps, returns HTTP 500, and auto-rolls
//! back to the last healthy generation.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use iris::codegen::llvm_orc::{is_orc_jit_available, OrcJitEngine};
use iris::error::CodegenError;
use iris::evolution::audit::{read_verified_records, EvolutionAuditLog, EvolutionEventKind};
use iris::evolution::manifest::{
    GatewayConcurrency, HostAbi, ProgramEntrypoint, ProgramManifest, StateContract,
    PROGRAM_MANIFEST_SCHEMA,
};
use iris::evolution::program::Scenario;
use iris::evolution::serve::{
    serve, LiveWatchdogConfig, ServeConfig, ServeEventKind, ServeOptions,
};
use iris::evolution::{compile_candidate, TrustedConstitution};
use serde_json::{json, Value};

fn http(address: SocketAddr, method: &str, path: &str, body: &str) -> (u16, Option<u64>, String) {
    let mut stream = TcpStream::connect(address).expect("connect");
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read response");
    let (head, body) = response.split_once("\r\n\r\n").expect("complete response");
    let status = head[9..12].parse().expect("status code");
    let generation = head
        .lines()
        .find_map(|line| line.strip_prefix("X-Iris-Generation: "))
        .map(|value| value.trim().parse().unwrap());
    (status, generation, body.to_owned())
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("iris_orc_trap_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn orc_jit_recovers_from_all_runtime_traps_without_killing_host() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC unavailable; orc_jit_recovers_from_all_runtime_traps skipped");
        return;
    }

    let source = r#"
def healthy(x: i64) -> i64 {
    return x + 42
}

def trap_bounds(idx: i64) -> i64 effect alloc {
    val xs: list<i64> = [10, 20, 30]
    return list_get(xs, idx)
}

def trap_div_zero(d: i64) -> i64 {
    return 100 / d
}

def trap_unwrap() -> i64 effect throw {
    val opt: option<i64> = none
    return unwrap(opt)
}

def trigger(s: str) -> str effect throw {
    if s == "boom" {
        panic("injected panic boom")
    }
    return s
}

def main() -> i64 {
    return healthy(0)
}
"#;

    let ir = compile_candidate(source, "trap_suite").expect("compile trap_suite");
    let engine = OrcJitEngine::new().expect("OrcJitEngine");
    let module = engine.load_module(&ir).expect("load_module");

    // 1. Out-of-bounds list index traps cleanly. An index in range reads
    // the element, so the trap below comes from the bounds check. (`xs` was
    // an unannotated `[10, 20, 30]`, a fixed array: `list_get` of one
    // crashed natively even in range, and is now a compile error, #165.)
    assert_eq!(module.call_i64_1("trap_bounds", 1).unwrap(), 20);
    let err = module.call_i64_1("trap_bounds", 99).unwrap_err();
    assert!(
        matches!(err, CodegenError::RuntimeTrap { .. }),
        "expected RuntimeTrap for bounds check, got: {err:?}"
    );
    assert_eq!(module.call_i64_1("healthy", 8).unwrap(), 50);

    // 2. Division by zero traps cleanly
    let err = module.call_i64_1("trap_div_zero", 0).unwrap_err();
    assert!(
        matches!(err, CodegenError::RuntimeTrap { .. }),
        "expected RuntimeTrap for div-by-zero, got: {err:?}"
    );
    assert_eq!(module.call_i64_1("healthy", 1).unwrap(), 43);

    // 3. unwrap(none) traps cleanly
    let err = module.call_i64_0("trap_unwrap").unwrap_err();
    assert!(
        matches!(err, CodegenError::RuntimeTrap { .. }),
        "expected RuntimeTrap for unwrap(none), got: {err:?}"
    );

    // 4. panic(msg) traps cleanly with message context
    assert_eq!(module.call_str_1("trigger", "safe").unwrap(), "safe");
    let err = module.call_str_1("trigger", "boom").unwrap_err();
    match &err {
        CodegenError::RuntimeTrap { function, detail } => {
            assert_eq!(function, "trigger");
            assert!(
                detail.contains("injected panic boom"),
                "unexpected panic trap detail: {detail}"
            );
        }
        other => panic!("expected RuntimeTrap for panic(), got: {other:?}"),
    }
    assert_eq!(
        module.call_str_1("trigger", "still_alive").unwrap(),
        "still_alive"
    );
}

#[test]
fn evolve_serve_survives_live_trap_and_auto_rolls_back() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC unavailable; evolve_serve trap test skipped");
        return;
    }

    let dir = scratch("serve_rollback");
    let manifest = ProgramManifest {
        schema: PROGRAM_MANIFEST_SCHEMA.to_owned(),
        program_id: "trap_resilient_service".to_owned(),
        entrypoints: vec![ProgramEntrypoint {
            gateway: "handle".to_owned(),
            symbol: "handle".to_owned(),
            abi: HostAbi::JsonV1,
            concurrency: GatewayConcurrency::Exclusive,
        }],
        state: Some(StateContract {
            schema: "calls/1".to_owned(),
            snapshot_symbol: "snapshot".to_owned(),
            import_symbol: "restore".to_owned(),
        }),
    };

    let v1 = r#"
var calls: i64 = 0

def handle(req: str) -> str effect alloc {
    calls = calls + 1
    if is_some(find(req, "ping")) {
        return "{\"ok\":false,\"calls\":" + to_str(calls) + "}"
    }
    return "{\"v\":1,\"calls\":" + to_str(calls) + "}"
}

def snapshot() -> str effect alloc {
    return to_str(calls)
}

def restore(raw: str) -> i64 effect throw {
    calls = unwrap(parse_i64(raw))
    return 0
}

def test_program() -> i64 effect alloc, throw {
    assert(handle("ping") == "{\"ok\":false,\"calls\":1}")
    assert(calls == 1)
    return 0
}

def test_transaction_rollback() -> i64 effect alloc, transaction, throw {
    val p: list<i64> = list(1)
    transaction_begin()
    list_push(p, 2)
    transaction_rollback()
    assert(list_len(p) == 1)
    return 0
}
"#;

    let v2_buggy = r#"
var calls: i64 = 0

def handle(req: str) -> str effect alloc, throw {
    calls = calls + 1
    if is_some(find(req, "TRIGGER_TRAP")) {
        panic("live zero-day input trap")
    }
    if is_some(find(req, "ping")) {
        return "{\"ok\":true,\"calls\":" + to_str(calls) + "}"
    }
    return "{\"v\":2,\"calls\":" + to_str(calls) + "}"
}

def snapshot() -> str effect alloc {
    return to_str(calls)
}

def restore(raw: str) -> i64 effect throw {
    calls = unwrap(parse_i64(raw))
    return 0
}

def test_program() -> i64 effect alloc, throw {
    assert(handle("ping") == "{\"ok\":true,\"calls\":1}")
    assert(calls == 1)
    return 0
}

def test_transaction_rollback() -> i64 effect alloc, transaction, throw {
    val p: list<i64> = list(1)
    transaction_begin()
    list_push(p, 2)
    transaction_rollback()
    assert(list_len(p) == 1)
    return 0
}
"#;

    let scenarios: Vec<Scenario> = serde_json::from_value(json!([
        {
            "name": "basic_handle",
            "steps": [
                {
                    "gateway": "handle",
                    "input": {"msg": "ping"},
                    "expected": {"ok": true, "calls": 1}
                }
            ]
        }
    ]))
    .unwrap();

    let events: Arc<Mutex<Vec<ServeEventKind>>> = Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&events);

    let constitution = TrustedConstitution::pinned(b"live-trap-rollback-constitution".to_vec());
    let options = ServeOptions {
        watchdog: LiveWatchdogConfig {
            enabled: true,
            max_error_rate: 1.0,
            max_p99_ms: 0.0,
            window_size: 10,
            max_consecutive_traps: 1,
        },
        ..ServeOptions::default()
    };

    let config = ServeConfig {
        manifest,
        baseline: compile_candidate(v1, "v1").unwrap(),
        scenarios,
        constitution,
        min_output: 0.0,
        max_output: 1_000_000.0,
        tests: Vec::new(),
        port: 0,
        max_body_bytes: 1 << 20,
        options,
    };

    let audit_path = dir.join("audit.jsonl");
    let audit = EvolutionAuditLog::open(&audit_path).unwrap();
    let (ready, addr_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        serve(
            config,
            audit,
            move |addr| ready.send(addr).unwrap(),
            move |ev| events_cb.lock().unwrap().push(ev.kind),
        )
    });
    let addr = addr_rx.recv().unwrap();

    // Gen 1 works
    let (s, gen_hdr, b) = http(addr, "POST", "/call/handle", r#"{"input":"alpha"}"#);
    assert_eq!(s, 200, "{b}");
    assert_eq!(gen_hdr, Some(1));
    assert!(b.contains("\"v\":1"), "{b}");

    // Promote v2 (passes canary scenarios!)
    let (s, gen_hdr, b) = http(addr, "POST", "/upgrade", v2_buggy);
    assert_eq!(s, 200, "{b}");
    assert_eq!(gen_hdr, Some(2));
    let parsed: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(parsed["generation"], 2);

    // Gen 2 handles normal traffic carrying state (`calls` 1 -> 2)
    let (s, gen_hdr, b) = http(addr, "POST", "/call/handle", r#"{"input":"beta"}"#);
    assert_eq!(s, 200, "{b}");
    assert_eq!(gen_hdr, Some(2));
    assert!(b.contains("\"v\":2") && b.contains("\"calls\":2"), "{b}");

    // Gen 2 receives trapping input -> must return 500 AND auto-roll back to gen 1
    let (s, _, b) = http(addr, "POST", "/call/handle", r#"{"input":"TRIGGER_TRAP"}"#);
    assert_eq!(s, 500, "{b}");
    assert!(b.contains("live zero-day input trap"), "{b}");

    // Subsequent call runs safely on rolled-back generation 1!
    let (s, gen_hdr, b) = http(addr, "POST", "/call/handle", r#"{"input":"gamma"}"#);
    assert_eq!(s, 200, "{b}");
    assert_eq!(gen_hdr, Some(1));
    assert!(b.contains("\"v\":1"), "{b}");

    let (s, _, _) = http(addr, "POST", "/shutdown", "");
    assert_eq!(s, 200);
    server.join().unwrap().unwrap();

    let recorded_events = events.lock().unwrap();
    assert!(recorded_events.contains(&ServeEventKind::RolledBack));

    let audit_records = read_verified_records(&audit_path).unwrap();
    assert!(audit_records
        .iter()
        .any(|r| r.event.kind == EvolutionEventKind::RolledBack));
}

#[test]
fn iris_call_trapped_recovers_from_hardware_access_violation() {
    extern "C" fn trigger_access_violation(_ctx: *mut std::ffi::c_void) {
        unsafe {
            // Rust 1.88 refuses a null pointer that it can see.
            let p: *const u64 = std::hint::black_box(std::ptr::null());
            let _ = std::ptr::read_volatile(p);
        }
    }

    let err = unsafe {
        iris::codegen::llvm_orc::call_trapped_raw(
            "hw_fault_probe",
            trigger_access_violation,
            std::ptr::null_mut(),
        )
    }
    .unwrap_err();
    match &err {
        CodegenError::RuntimeTrap { function, detail } => {
            assert_eq!(function, "hw_fault_probe");
            assert!(
                detail.contains("hardware trap"),
                "expected hardware trap detail, got: {detail}"
            );
        }
        other => panic!("expected RuntimeTrap for hardware fault, got: {other:?}"),
    }

    // Verify healthy ORC JIT calls keep working on the same thread afterwards!
    if is_orc_jit_available() {
        let mod_ir =
            compile_candidate("def ok_fn(x: i64) -> i64 { return x + 7 }", "after_hw_trap")
                .unwrap();
        let engine = OrcJitEngine::new().unwrap();
        let jit_mod = engine.load_module(&mod_ir).unwrap();
        assert_eq!(jit_mod.call_i64_1("ok_fn", 35).unwrap(), 42);
    }
}
