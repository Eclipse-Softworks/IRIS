//! Phase 2.2: Out-of-process OS-sandboxed live execution workers (`--live-sandbox`).
//!
//! Verifies that `iris evolve-serve` and `SandboxedProgramHost` compile
//! generations into standalone binaries running inside the platform OS sandbox
//! (Windows LPAC + Job Object / Linux Landlock + seccomp / macOS Seatbelt) over
//! binary length-framed JSON pipes, carry state across isolated processes on
//! upgrade, survive live traps, and auto-roll back to generation 1.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;

use iris::codegen::llvm_orc::is_orc_jit_available;
use iris::evolution::audit::{read_verified_records, EvolutionAuditLog, EvolutionEventKind};
use iris::evolution::live_worker::SandboxedProgramHost;
use iris::evolution::manifest::{
    GatewayConcurrency, HostAbi, ProgramEntrypoint, ProgramManifest, StateContract,
    PROGRAM_MANIFEST_SCHEMA,
};
use iris::evolution::program::Scenario;
use iris::evolution::serve::{serve, LiveWatchdogConfig, ServeConfig, ServeOptions};
use iris::evolution::{compile_candidate, EvolutionError, TrustedConstitution};
use iris::sandbox::{NativeSandbox, ResourceLimits};
use serde_json::{json, Value};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("iris_live_sb_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn http_req(
    addr: SocketAddr,
    method: &str,
    path: &str,
    ct: &str,
    body: &[u8],
) -> (u16, Option<u64>, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut resp = Vec::new();
    s.read_to_end(&mut resp).unwrap();
    let end = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let hdr = String::from_utf8_lossy(&resp[..end]);
    let status: u16 = hdr[9..12].parse().unwrap();
    let gen_hdr = hdr
        .lines()
        .find_map(|l| l.strip_prefix("X-Iris-Generation: "))
        .map(|v| v.trim().parse().unwrap());
    (status, gen_hdr, resp[end + 4..].to_vec())
}

#[test]
fn sandboxed_program_host_runs_upgrades_and_rolls_back_across_appcontainer_processes() {
    if !NativeSandbox::detect().availability().is_enforced() {
        eprintln!("enforced OS sandbox unavailable; live sandbox worker host test skipped");
        return;
    }

    let manifest = ProgramManifest {
        schema: PROGRAM_MANIFEST_SCHEMA.to_owned(),
        program_id: "sandboxed_worker_host".to_owned(),
        entrypoints: vec![
            ProgramEntrypoint {
                gateway: "inspect".to_owned(),
                symbol: "inspect".to_owned(),
                abi: HostAbi::BytesV1,
                concurrency: GatewayConcurrency::Parallel,
            },
            ProgramEntrypoint {
                gateway: "score".to_owned(),
                symbol: "score".to_owned(),
                abi: HostAbi::BatchF64V1,
                concurrency: GatewayConcurrency::Parallel,
            },
            ProgramEntrypoint {
                gateway: "handle".to_owned(),
                symbol: "handle".to_owned(),
                abi: HostAbi::JsonV1,
                concurrency: GatewayConcurrency::Exclusive,
            },
        ],
        state: None,
    };

    let v1_src = r#"
var calls: i64 = 0

def inspect(frame: list<i64>) -> list<i64> effect alloc {
    val out: list<i64> = list()
    var i = 0
    while i < len(frame) {
        push(out, bxor(list_get(frame, i), 1))
        i = i + 1
    }
    return out
}

def score(xs: list<f64>) -> list<f64> effect alloc {
    val out: list<f64> = list()
    var i = 0
    while i < len(xs) {
        push(out, list_get(xs, i) * 2.0)
        i = i + 1
    }
    return out
}

def handle(req: str) -> str effect alloc {
    calls = calls + 1
    return "{\"v\":1,\"calls\":" + to_str(calls) + "}"
}
"#;

    let v2_src = r#"
var calls: i64 = 0

def inspect(frame: list<i64>) -> list<i64> effect alloc {
    val out: list<i64> = list()
    var i = 0
    while i < len(frame) {
        push(out, bxor(list_get(frame, i), 2))
        i = i + 1
    }
    return out
}

def score(xs: list<f64>) -> list<f64> effect alloc {
    val out: list<f64> = list()
    var i = 0
    while i < len(xs) {
        push(out, list_get(xs, i) * 3.0)
        i = i + 1
    }
    return out
}

def handle(req: str) -> str effect alloc, throw {
    calls = calls + 1
    if is_some(find(req, "TRAP")) {
        panic("worker trap isolated")
    }
    return "{\"v\":2,\"calls\":" + to_str(calls) + "}"
}
"#;

    let m1 = compile_candidate(v1_src, "sb_v1").unwrap();
    let m2 = compile_candidate(v2_src, "sb_v2").unwrap();
    let host = SandboxedProgramHost::new(manifest, ResourceLimits::default());
    assert_eq!(host.install_baseline(&m1).unwrap(), 1);

    // Gen 1 binary + batch + stateful JSON
    assert_eq!(
        host.call_bytes("inspect", &[0x00, 0x41, 0xff]).unwrap().1,
        vec![0x01, 0x40, 0xfe]
    );
    assert_eq!(
        host.call_f64_batch("score", &[1.5, -2.0]).unwrap().1,
        vec![3.0, -4.0]
    );
    let (g, out) = host.call("handle", &json!({"msg": "a"})).unwrap();
    assert_eq!(g, 1);
    assert_eq!(out["v"], 1);
    assert_eq!(out["calls"], 1);

    // Promote to gen 2 carrying `calls == 1` across OS processes!
    let summary = host.promote(2, &m2).unwrap();
    assert_eq!(summary.carried, vec!["calls".to_owned()]);

    let (g, out) = host.call("handle", &json!({"msg": "b"})).unwrap();
    assert_eq!(g, 2);
    assert_eq!(out["v"], 2);
    assert_eq!(out["calls"], 2);
    assert_eq!(
        host.call_bytes("inspect", &[0x00, 0x05]).unwrap().1,
        vec![0x02, 0x07]
    );

    // Trap inside gen 2 returns RuntimeTrap without killing coordinator
    let err = host.call("handle", &json!({"msg": "TRAP"})).unwrap_err();
    assert!(
        matches!(err, EvolutionError::RuntimeTrap { .. }),
        "expected RuntimeTrap from worker, got: {err:?}"
    );

    // Rollback to gen 1 carrying live `calls` back!
    let (restored, _) = host.rollback_if_active_generation(2).unwrap().unwrap();
    assert_eq!(restored, 1);
    let (g, out) = host.call("handle", &json!({"msg": "c"})).unwrap();
    assert_eq!(g, 1);
    assert_eq!(out["v"], 1);
    assert!(out["calls"].as_i64().unwrap() >= 3, "{out}");

    host.shutdown();
}

#[test]
fn evolve_serve_live_sandbox_promotes_and_auto_rolls_back() {
    if !NativeSandbox::detect().availability().is_enforced() || !is_orc_jit_available() {
        eprintln!(
            "enforced OS sandbox or ORC unavailable; evolve_serve --live-sandbox test skipped"
        );
        return;
    }

    let dir = scratch("serve");
    let manifest = ProgramManifest {
        schema: PROGRAM_MANIFEST_SCHEMA.to_owned(),
        program_id: "live_sandbox_service".to_owned(),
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

    let v2 = r#"
var calls: i64 = 0

def handle(req: str) -> str effect alloc, throw {
    calls = calls + 1
    if is_some(find(req, "TRIGGER_TRAP")) {
        panic("live sandbox trap")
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
            "name": "ping_check",
            "steps": [{
                "gateway": "handle",
                "input": {"msg": "ping"},
                "expected": {"ok": true, "calls": 1}
            }]
        }
    ]))
    .unwrap();

    let options = ServeOptions {
        live_sandbox: Some(ResourceLimits::default()),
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
        constitution: TrustedConstitution::pinned(b"live-sandbox-constitution".to_vec()),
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
    let server =
        std::thread::spawn(move || serve(config, audit, move |a| ready.send(a).unwrap(), |_| {}));
    // If the server ends before it is ready, say why instead of only that it ended.
    let Ok(addr) = addr_rx.recv() else {
        panic!(
            "the server ended before it was ready: {:?}",
            server.join().map(|r| r.map(|_| ()))
        );
    };

    // Health confirms live_sandbox: true
    let (st, _, body) = http_req(addr, "GET", "/health", "application/json", b"");
    assert_eq!(st, 200);
    let h: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(h["live_sandbox"], true, "{h}");

    // Call on gen 1
    let (st, gen_hdr, body) = http_req(
        addr,
        "POST",
        "/call/handle",
        "application/json",
        br#"{"msg":"one"}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen_hdr, Some(1));
    let out: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(out["calls"], 1);

    // Upgrade to gen 2
    let (st, gen_hdr, body) = http_req(addr, "POST", "/upgrade", "text/plain", v2.as_bytes());
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(gen_hdr, Some(2));

    // Call on gen 2 sees carried state
    let (st, gen_hdr, body) = http_req(
        addr,
        "POST",
        "/call/handle",
        "application/json",
        br#"{"msg":"two"}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen_hdr, Some(2));
    let out: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(out["v"], 2);
    assert_eq!(out["calls"], 2);

    // Trigger trap -> HTTP 500 + auto-rollback to gen 1
    let (st, _, body) = http_req(
        addr,
        "POST",
        "/call/handle",
        "application/json",
        br#"{"msg":"TRIGGER_TRAP"}"#,
    );
    assert_eq!(st, 500, "{}", String::from_utf8_lossy(&body));

    // Subsequent request runs cleanly in restored gen 1 AppContainer worker!
    let (st, gen_hdr, body) = http_req(
        addr,
        "POST",
        "/call/handle",
        "application/json",
        br#"{"msg":"three"}"#,
    );
    assert_eq!(st, 200);
    assert_eq!(gen_hdr, Some(1));
    let out: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(out["v"], 1);

    let (st, _, _) = http_req(addr, "POST", "/shutdown", "text/plain", b"");
    assert_eq!(st, 200);
    server.join().unwrap().unwrap();

    let records = read_verified_records(&audit_path).unwrap();
    assert!(records
        .iter()
        .any(|r| r.event.kind == EvolutionEventKind::RolledBack));
}
