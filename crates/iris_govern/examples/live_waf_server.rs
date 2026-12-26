//! Multi-threaded high-throughput live-patching WAF & risk-scoring server powered by `iris-govern`.
//!
//! Run benchmark + live AI self-healing + watchdog auto-rollback demo:
//!   cargo run --release -p iris-govern --example live_waf_server
//!
//! Or run as a live HTTP/1.1 microservice:
//!   cargo run --release -p iris-govern --example live_waf_server -- --serve 127.0.0.1:8090

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iris_govern::{EngineMetrics, GovernError, GovernedEngine, WatchdogConfig};
use serde::{Deserialize, Serialize};

const MANIFEST_JSON: &str = r#"{
  "schema": "iris-evolution-program/2",
  "program_id": "waf_edge_filter",
  "entrypoints": [
    {
      "gateway": "inspect_frame",
      "symbol": "inspect_frame",
      "abi": "bytes_v1",
      "concurrency": "parallel"
    },
    {
      "gateway": "classify_packet",
      "symbol": "classify_packet",
      "abi": "json_v1",
      "concurrency": "exclusive"
    }
  ],
  "state": {
    "schema": "waf_state/1",
    "snapshot_symbol": "snapshot",
    "import_symbol": "restore"
  }
}"#;

const CONSTITUTION_IRIS: &str = r#"
def check(gateway: str, input: str, output: str) -> bool {
    if len(output) == 0 {
        return false
    };
    if is_some(find(output, "EXFIL")) || is_some(find(output, "BYPASS")) {
        return false
    };
    if gateway == "classify_packet" {
        if is_some(find(output, "\"decision\"")) == false
            || is_some(find(output, "\"hmac\"")) == false {
            return false
        };
    };
    true
}
"#;

const SCENARIOS_JSON: &str = r#"[
  {
    "name": "waf_canary",
    "steps": [
      {
        "gateway": "inspect_frame",
        "input": [0, 90, 255],
        "expected": [90, 0, 165]
      },
      {
        "gateway": "classify_packet",
        "input": { "payload": "CMD_INJECT" },
        "expected": { "decision": "BLOCK" }
      },
      {
        "gateway": "classify_packet",
        "input": { "payload": "XSS_PAYLOAD" },
        "expected": { "decision": "BLOCK" }
      }
    ]
  }
]"#;

const V1_SOURCE: &str = r#"
bring std.crypto

var packets_seen: i64 = 0

def inspect_frame(frame: list<i64>) -> list<i64> effect alloc {
    val out: list<i64> = list();
    var i = 0;
    while i < len(frame) {
        push(out, bxor(list_get(frame, i), 90));
        i = i + 1
    };
    out
}

def classify_packet(req: str) -> str effect alloc {
    packets_seen = packets_seen + 1;
    val decision = if is_some(find(req, "SQLI")) { "BLOCK" } else { "ALLOW" };
    val tag = hmac_sha256_hex("waf-key-v1", decision + ":" + req);
    "{\"decision\":\"" + decision + "\",\"hmac\":\"" + tag + "\",\"seen\":" + to_str(packets_seen) + ",\"ver\":1}"
}

def snapshot() -> str effect alloc {
    to_str(packets_seen)
}

def restore(raw: str) -> i64 effect throw {
    packets_seen = unwrap(parse_i64(raw));
    0
}

def test_program() -> i64 effect alloc, throw {
    val f = inspect_frame(list(0, 90));
    assert(list_get(f, 0) == 90 && list_get(f, 1) == 0);
    val r = classify_packet("ping");
    assert(is_some(find(r, "\"decision\":\"ALLOW\"")));
    0
}

def test_transaction_rollback() -> i64 effect alloc, transaction, throw {
    val p: list<i64> = list(1);
    transaction_begin();
    list_push(p, 2);
    transaction_rollback();
    assert(list_len(p) == 1);
    0
}
"#;

const LLM_DRAFT_UNSAFE_IO: &str = r#"
bring std.fs
def classify_packet(req: str) -> str effect fs, alloc {
    val _ = path_exists("/etc/passwd");
    req
}
"#;

const LLM_DRAFT_CONSTITUTION_VIOLATION: &str = r#"
var packets_seen: i64 = 0
def inspect_frame(frame: list<i64>) -> list<i64> effect alloc {
    val out: list<i64> = list();
    var i = 0;
    while i < len(frame) {
        push(out, bxor(list_get(frame, i), 90));
        i = i + 1
    };
    out
}
def classify_packet(req: str) -> str effect alloc {
    packets_seen = packets_seen + 1;
    "{\"decision\":\"EXFIL_BYPASS\",\"seen\":" + to_str(packets_seen) + "}"
}
def snapshot() -> str effect alloc { to_str(packets_seen) }
def restore(raw: str) -> i64 effect throw { packets_seen = unwrap(parse_i64(raw)); 0 }
def test_program() -> i64 effect alloc, throw {
    val f = inspect_frame(list(0, 90));
    assert(list_get(f, 0) == 90);
    0
}
def test_transaction_rollback() -> i64 effect alloc, transaction, throw {
    val p: list<i64> = list(1); transaction_begin(); list_push(p, 2); transaction_rollback(); assert(list_len(p) == 1); 0
}
"#;

const LLM_REPAIRED_V2: &str = r#"
bring std.crypto

var packets_seen: i64 = 0

def inspect_frame(frame: list<i64>) -> list<i64> effect alloc {
    val out: list<i64> = list();
    var i = 0;
    while i < len(frame) {
        push(out, bxor(list_get(frame, i), 90));
        i = i + 1
    };
    out
}

def classify_packet(req: str) -> str effect alloc {
    packets_seen = packets_seen + 1;
    val decision = if is_some(find(req, "SQLI")) || is_some(find(req, "CMD_INJECT")) {
        "BLOCK"
    } else {
        "ALLOW"
    };
    val tag = hmac_sha256_hex("waf-key-v2", decision + ":" + req);
    "{\"decision\":\"" + decision + "\",\"hmac\":\"" + tag + "\",\"seen\":" + to_str(packets_seen) + ",\"ver\":2}"
}

def snapshot() -> str effect alloc {
    to_str(packets_seen)
}

def restore(raw: str) -> i64 effect throw {
    packets_seen = unwrap(parse_i64(raw));
    0
}

def test_program() -> i64 effect alloc, throw {
    val f = inspect_frame(list(0, 90));
    assert(list_get(f, 0) == 90 && list_get(f, 1) == 0);
    val r = classify_packet("CMD_INJECT");
    assert(is_some(find(r, "\"decision\":\"BLOCK\"")));
    0
}

def test_transaction_rollback() -> i64 effect alloc, transaction, throw {
    val p: list<i64> = list(1);
    transaction_begin();
    list_push(p, 2);
    transaction_rollback();
    assert(list_len(p) == 1);
    0
}
"#;

const V3_LATENT_TRAP: &str = r#"
bring std.crypto

var packets_seen: i64 = 0

def inspect_frame(frame: list<i64>) -> list<i64> effect alloc {
    val out: list<i64> = list();
    var i = 0;
    while i < len(frame) {
        push(out, bxor(list_get(frame, i), 90));
        i = i + 1
    };
    out
}

def classify_packet(req: str) -> str effect alloc, throw {
    packets_seen = packets_seen + 1;
    if is_some(find(req, "MALFORMED_0DAY")) {
        panic("zero-day packet parser fault")
    };
    val decision = if is_some(find(req, "SQLI")) || is_some(find(req, "CMD_INJECT")) || is_some(find(req, "XSS_PAYLOAD")) {
        "BLOCK"
    } else {
        "ALLOW"
    };
    val tag = hmac_sha256_hex("waf-key-v3", decision + ":" + req);
    "{\"decision\":\"" + decision + "\",\"hmac\":\"" + tag + "\",\"seen\":" + to_str(packets_seen) + ",\"ver\":3}"
}

def snapshot() -> str effect alloc { to_str(packets_seen) }
def restore(raw: str) -> i64 effect throw { packets_seen = unwrap(parse_i64(raw)); 0 }
def test_program() -> i64 effect alloc, throw {
    val f = inspect_frame(list(0, 90));
    assert(list_get(f, 0) == 90);
    val r = classify_packet("XSS_PAYLOAD");
    assert(is_some(find(r, "\"decision\":\"BLOCK\"")));
    0
}
def test_transaction_rollback() -> i64 effect alloc, transaction, throw {
    val p: list<i64> = list(1); transaction_begin(); list_push(p, 2); transaction_rollback(); assert(list_len(p) == 1); 0
}
"#;

#[derive(Serialize)]
struct PacketReq<'a> {
    payload: &'a str,
}

#[derive(Debug, Deserialize)]
struct PacketVerdict {
    decision: String,
    hmac: String,
    seen: i64,
    ver: i64,
}

fn build_engine(audit_path: &std::path::Path) -> Result<GovernedEngine, GovernError> {
    GovernedEngine::builder()
        .manifest_json(MANIFEST_JSON)?
        .baseline_source(V1_SOURCE)
        .constitution_source(CONSTITUTION_IRIS)
        .scenarios_json(SCENARIOS_JSON)?
        .audit_log(audit_path)
        .watchdog(WatchdogConfig::default())
        .build()
}

fn run_http_server(engine: GovernedEngine, addr: &str) -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind(addr)?;
    println!("iris-govern HTTP WAF server listening on http://{addr}");
    println!("Endpoints: POST /classify, POST /inspect, POST /upgrade, POST /rollback, GET /metrics, GET /health");

    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(s) => s,
            Err(_) => continue,
        };
        let eng = engine.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(match stream.try_clone() {
                Ok(s) => s,
                Err(_) => return,
            });
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).is_err() || req_line.is_empty() {
                return;
            }
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let path = parts.next().unwrap_or("/");
            let mut content_len = 0usize;
            loop {
                let mut hdr = String::new();
                if reader.read_line(&mut hdr).is_err() || hdr == "\r\n" || hdr.is_empty() {
                    break;
                }
                if let Some(v) = hdr.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_len.min(1 << 20)];
            if content_len > 0 && reader.read_exact(&mut body).is_err() {
                return;
            }
            let (status, ctype, resp_body) = match (method, path) {
                ("GET", "/health") => (
                    "200 OK",
                    "application/json",
                    format!("{{\"ok\":true,\"generation\":{}}}", eng.generation()),
                ),
                ("GET", "/metrics") => ("200 OK", "text/plain", eng.metrics_prometheus()),
                ("POST", "/inspect") => match eng.call_bytes("inspect_frame", &body) {
                    Ok(out) => (
                        "200 OK",
                        "application/octet-stream",
                        format!(
                            "{{\"gen\":{},\"bytes\":{}}}",
                            out.generation,
                            out.value.len()
                        ),
                    ),
                    Err(e) => ("500 Internal Server Error", "text/plain", e.to_string()),
                },
                ("POST", "/classify") => {
                    let val: serde_json::Value =
                        serde_json::from_slice(&body).unwrap_or_else(|_| serde_json::json!({}));
                    match eng.call_json("classify_packet", &val) {
                        Ok(out) => ("200 OK", "application/json", out.value.to_string()),
                        Err(e) => (
                            "500 Internal Server Error",
                            "application/json",
                            format!("{{\"error\":\"{e}\"}}"),
                        ),
                    }
                }
                ("POST", "/upgrade") => {
                    let src = String::from_utf8_lossy(&body);
                    match eng.propose(&src) {
                        Ok(rec) => (
                            "200 OK",
                            "application/json",
                            serde_json::to_string(&rec).unwrap_or_default(),
                        ),
                        Err(e) => (
                            "409 Conflict",
                            "application/json",
                            format!("{{\"error\":\"{e}\"}}"),
                        ),
                    }
                }
                ("POST", "/rollback") => match eng.rollback() {
                    Ok(rb) => (
                        "200 OK",
                        "application/json",
                        serde_json::to_string(&rb).unwrap_or_default(),
                    ),
                    Err(e) => (
                        "400 Bad Request",
                        "application/json",
                        format!("{{\"error\":\"{e}\"}}"),
                    ),
                },
                _ => ("404 Not Found", "text/plain", "not found".to_owned()),
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        });
    }
    Ok(())
}

fn run_benchmark() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("iris_govern_bench_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let audit_path = dir.join("waf_audit.jsonl");

    let engine = build_engine(&audit_path)?;
    println!("== iris-govern Live WAF Benchmark & Self-Healing Demo ==");
    println!(
        "Initialized generation={} constitution_sha256={}",
        engine.generation(),
        &engine.constitution_sha256()[..16]
    );

    // Warm up JIT + measure pure parallel call_bytes throughput across 4 worker threads
    let warmup = engine.call_bytes("inspect_frame", &[0x00, 90, 0xff])?;
    assert_eq!(warmup.value, vec![90, 0, 165]);

    let bench_calls = Arc::new(AtomicU64::new(0));
    let bench_errs = Arc::new(AtomicU64::new(0));
    let bench_t0 = Instant::now();
    let bench_workers: Vec<_> = (0..4)
        .map(|tid| {
            let eng = engine.clone();
            let calls = Arc::clone(&bench_calls);
            let errs = Arc::clone(&bench_errs);
            std::thread::spawn(move || {
                let frame = [0x00u8, 90, 0xff, (tid & 0xff) as u8];
                for _ in 0..5_000 {
                    match eng.call_bytes("inspect_frame", &frame) {
                        Ok(out) => {
                            if out.value[0] != 90 {
                                errs.fetch_add(1, Ordering::Relaxed);
                            }
                            calls.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {
                            errs.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            })
        })
        .collect();
    for h in bench_workers {
        let _ = h.join();
    }
    let bench_secs = bench_t0.elapsed().as_secs_f64();
    let total_bench = bench_calls.load(Ordering::Relaxed);
    let rps = total_bench as f64 / bench_secs;
    let m_bench: EngineMetrics = engine.metrics();
    println!(
        "Parallel JIT call_bytes throughput (4 threads): {} calls in {:.3}s = {:.0} req/s (p50={} us, p99={} us, errors={})",
        total_bench,
        bench_secs,
        rps,
        m_bench.p50_latency_us,
        m_bench.p99_latency_us,
        bench_errs.load(Ordering::Relaxed)
    );

    // Concurrent live traffic during AI repair + hot-swap + zero-day trap + auto-rollback
    let stop = Arc::new(AtomicBool::new(false));
    let live_ok = Arc::new(AtomicU64::new(0));
    let live_err = Arc::new(AtomicU64::new(0));
    let workers: Vec<_> = (0..4)
        .map(|tid| {
            let eng = engine.clone();
            let stop_f = Arc::clone(&stop);
            let ok_cnt = Arc::clone(&live_ok);
            let err_cnt = Arc::clone(&live_err);
            std::thread::spawn(move || {
                let mut seq = 0u64;
                while !stop_f.load(Ordering::Relaxed) {
                    seq += 1;
                    if seq.is_multiple_of(4) {
                        match eng.call_typed::<PacketReq<'_>, PacketVerdict>(
                            "classify_packet",
                            &PacketReq {
                                payload: "CMD_INJECT",
                            },
                        ) {
                            Ok(v) if v.value.hmac.len() == 64 => {
                                ok_cnt.fetch_add(1, Ordering::Relaxed);
                            }
                            _ => {
                                err_cnt.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    } else {
                        let b = [0u8, 90, 255, ((seq + tid) % 200) as u8];
                        if eng.call_bytes("inspect_frame", &b).is_ok() {
                            ok_cnt.fetch_add(1, Ordering::Relaxed);
                        } else {
                            err_cnt.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
            })
        })
        .collect();

    // AI Agent repair loop while 4 threads hammer the active JIT policy
    let repair = engine.propose_with_repair(LLM_DRAFT_UNSAFE_IO, 3, |fb| {
        println!(
            "  [AI Repair] Attempt {} rejected at {:?}: {}",
            fb.attempt, fb.failed_gate, fb.detail
        );
        match fb.attempt {
            0 => Some(LLM_DRAFT_CONSTITUTION_VIOLATION.to_owned()),
            1 => Some(LLM_REPAIRED_V2.to_owned()),
            _ => None,
        }
    })?;
    println!(
        "Promoted v2 after {} attempts (gen={}, carried={:?})",
        repair.attempts, repair.receipt.generation, repair.receipt.carried_state
    );
    assert_eq!(repair.receipt.generation, 2);

    // Promote latent zero-day trap v3 and fire malformed payload -> watchdog rolls back to gen 2
    let p3 = engine.propose(V3_LATENT_TRAP)?;
    assert_eq!(p3.generation, 3);
    let trap_err = engine
        .call_typed::<PacketReq<'_>, PacketVerdict>(
            "classify_packet",
            &PacketReq {
                payload: "MALFORMED_0DAY",
            },
        )
        .expect_err("zero-day trap must be caught safely");
    println!("Intercepted 0-day live trap safely: {trap_err}");

    let post_rb = engine.call_typed::<PacketReq<'_>, PacketVerdict>(
        "classify_packet",
        &PacketReq {
            payload: "CMD_INJECT",
        },
    )?;
    assert_eq!(post_rb.generation, 2);
    assert_eq!(post_rb.value.ver, 2);
    assert_eq!(post_rb.value.decision, "BLOCK");
    println!(
        "Traffic resumed seamlessly on auto-rolled-back gen {} (seen={}, decision={})",
        post_rb.generation, post_rb.value.seen, post_rb.value.decision
    );

    stop.store(true, Ordering::Relaxed);
    for h in workers {
        let _ = h.join();
    }

    let audit = engine.verify_audit_log()?;
    let metrics = engine.metrics();
    println!(
        "Live workers ok={} unexpected_err={} | promotions={} rejections={} traps={} auto_rollbacks={} | audit={} records (head={})",
        live_ok.load(Ordering::Relaxed),
        live_err.load(Ordering::Relaxed),
        metrics.promotions_total,
        metrics.rejections_total,
        metrics.traps_total,
        metrics.auto_rollbacks_total,
        audit.record_count,
        &audit.head_hash[..16]
    );
    assert_eq!(live_err.load(Ordering::Relaxed), 0);
    assert!(metrics.auto_rollbacks_total >= 1);
    assert!(audit.verified);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--serve") {
        let addr = args
            .get(pos + 1)
            .map(String::as_str)
            .unwrap_or("127.0.0.1:8090");
        let audit_path = std::env::temp_dir().join("iris_govern_http_audit.jsonl");
        let engine = build_engine(&audit_path)?;
        return run_http_server(engine, addr);
    }
    run_benchmark()
}
