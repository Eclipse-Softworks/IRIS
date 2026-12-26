//! Integration tests for `iris-govern`:
//! 1. Builder, typed/bytes/f64 calls, constitution SHA-256 pinning, Gate 1/5 rejections.
//! 2. `propose_with_repair`, `llm_system_prompt`, manual state-carrying rollback, HMAC audit checkpoints.
//! 3. Concurrent multi-threaded load across hot-swap + 0-day trap + automatic watchdog rollback.
//! 4. Out-of-process OS-sandboxed live execution (Windows AppContainer / OS sandbox).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use iris::codegen::llvm_orc::is_orc_jit_available;
use iris::sandbox::NativeSandbox;
use iris_govern::{
    AuditTrustPolicy, Gate, GovernError, GovernedEngine, ResourceLimits, WatchdogConfig,
};
use serde::{Deserialize, Serialize};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("iris_govern_{name}_{}_{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn project_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../projects/defense_edge_agent")
}

#[derive(Serialize)]
struct PacketInput<'a> {
    payload: &'a str,
}

#[derive(Debug, Deserialize)]
struct PacketOutput {
    decision: String,
    hmac: String,
    seen: i64,
    ver: i64,
}

#[test]
fn builder_typed_calls_constitution_pin_and_gate_rejections() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC unavailable; test skipped");
        return;
    }
    let dir = project_dir();
    let bad_pin = GovernedEngine::from_dir(&dir)
        .unwrap()
        .pin_constitution_sha256("0000000000000000000000000000000000000000000000000000000000000000")
        .build();
    assert!(matches!(
        bad_pin,
        Err(GovernError::ConstitutionPinMismatch { .. })
    ));

    let work = TempDir::new("pin_and_gates");
    let audit = work.0.join("audit.jsonl");
    let engine = GovernedEngine::from_dir(&dir)
        .unwrap()
        .audit_log(&audit)
        .build()
        .unwrap();

    assert_eq!(engine.generation(), 1);
    assert_eq!(engine.constitution_sha256().len(), 64);

    // Re-open pinned to exact observed SHA-256 to prove pin succeeds cleanly.
    let engine_pinned = GovernedEngine::from_dir(&dir)
        .unwrap()
        .pin_constitution_sha256(engine.constitution_sha256())
        .build()
        .unwrap();
    assert_eq!(engine_pinned.generation(), 1);

    let bytes_out = engine
        .call_bytes("inspect_frame", &[0x00, 90, 0xff])
        .unwrap();
    assert_eq!(bytes_out.value, vec![90, 0, 255 ^ 90]);

    let f64_out = engine
        .call_f64_batch("score_telemetry", &[2.0, -4.0])
        .unwrap();
    assert_eq!(f64_out.value, vec![3.0, -6.0]);

    let pkt = engine
        .call_typed::<PacketInput<'_>, PacketOutput>(
            "classify_packet",
            &PacketInput {
                payload: "HEALTH_CHECK",
            },
        )
        .unwrap();
    assert_eq!(pkt.generation, 1);
    assert_eq!(pkt.value.decision, "ALLOW");
    assert_eq!(pkt.value.ver, 1);
    assert_eq!(pkt.value.seen, 1);
    assert_eq!(pkt.value.hmac.len(), 64);

    // Gate 1 safe-subset rejection: filesystem/process/net imports are blocked.
    let io_cand = r#"
bring std.fs
def classify_packet(req: str) -> str effect fs, alloc {
    val _ = path_exists("/tmp/x");
    req
}
"#;
    let err_io = engine.propose(io_cand).unwrap_err();
    assert!(
        matches!(
            err_io,
            GovernError::GateRejected {
                gate: Gate::LanguageSafety,
                ..
            }
        ),
        "unexpected error: {err_io}"
    );

    // Gate 5 safety constitution rejection.
    let unsafe_src = std::fs::read_to_string(dir.join("candidates/unsafe_policy.iris")).unwrap();
    let err_const = engine.propose(&unsafe_src).unwrap_err();
    assert!(
        matches!(
            err_const,
            GovernError::GateRejected {
                gate: Gate::SafetyConstitution,
                ..
            }
        ),
        "unexpected error: {err_const}"
    );
    assert_eq!(engine.generation(), 1);
}

#[test]
fn propose_with_repair_rollback_and_hmac_audit_checkpoint() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC unavailable; test skipped");
        return;
    }
    let dir = project_dir();
    let work = TempDir::new("repair_audit");
    let log_dir = work.0.join("logs");
    let ckpt_dir = work.0.join("checkpoints");
    std::fs::create_dir_all(&log_dir).unwrap();
    std::fs::create_dir_all(&ckpt_dir).unwrap();

    let audit_log = log_dir.join("audit.jsonl");
    let primary_ckpt = ckpt_dir.join("head.json");
    let mirror_ckpt = ckpt_dir.join("head.mirror.json");
    let trust = AuditTrustPolicy {
        hmac_key: Some(b"iris-govern-test-hmac-key".to_vec()),
        checkpoint_mirrors: vec![mirror_ckpt.clone()],
        require_separate_domain: true,
    };

    let engine = GovernedEngine::from_dir(&dir)
        .unwrap()
        .audit_log(&audit_log)
        .audit_checkpoint(&primary_ckpt, trust)
        .build()
        .unwrap();

    let prompt = engine.llm_system_prompt();
    assert!(prompt.contains("classify_packet"));
    assert!(prompt.contains(engine.constitution_sha256()));
    assert!(prompt.contains("snapshot"));

    // Drive stateful call on Gen 1 so state handoff count = 1.
    let c1 = engine
        .call_typed::<PacketInput<'_>, PacketOutput>(
            "classify_packet",
            &PacketInput { payload: "PING" },
        )
        .unwrap();
    assert_eq!(c1.value.seen, 1);

    // Multi-step repair: syntax error -> Gate 5 constitution violation -> valid v2!
    let unsafe_src = std::fs::read_to_string(dir.join("candidates/unsafe_policy.iris")).unwrap();
    let v2_src = std::fs::read_to_string(dir.join("v2.iris")).unwrap();
    let outcome = engine
        .propose_with_repair("def broken( {", 3, |fb| match fb.attempt {
            0 => {
                assert!(fb.failed_gate.is_none());
                Some(unsafe_src.clone())
            }
            1 => {
                assert_eq!(fb.failed_gate, Some(Gate::SafetyConstitution));
                Some(v2_src.clone())
            }
            _ => None,
        })
        .unwrap();

    assert_eq!(outcome.attempts, 3);
    assert_eq!(outcome.receipt.generation, 2);
    assert!(outcome
        .receipt
        .carried_state
        .contains(&"packets_seen".to_owned()));

    // Verify state carried into Gen 2.
    let c2 = engine
        .call_typed::<PacketInput<'_>, PacketOutput>(
            "classify_packet",
            &PacketInput {
                payload: "CMD_INJECT",
            },
        )
        .unwrap();
    assert_eq!(c2.generation, 2);
    assert_eq!(c2.value.ver, 2);
    assert_eq!(c2.value.decision, "BLOCK");
    assert_eq!(c2.value.seen, 2);

    // Manual rollback carries state back to Gen 1.
    let rb = engine.rollback().unwrap();
    assert_eq!(rb.generation, 1);
    let c3 = engine
        .call_typed::<PacketInput<'_>, PacketOutput>(
            "classify_packet",
            &PacketInput { payload: "OK" },
        )
        .unwrap();
    assert_eq!(c3.generation, 1);
    assert_eq!(c3.value.ver, 1);
    assert_eq!(c3.value.seen, 3);

    // Verify HMAC-authenticated hash chain and mirror checkpoint.
    assert!(primary_ckpt.is_file());
    assert!(mirror_ckpt.is_file());
    let report = engine.verify_audit_log().unwrap();
    assert!(report.verified);
    assert!(report.record_count >= 10);
}

#[test]
fn concurrent_hot_swap_and_watchdog_auto_rollback_under_load() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC unavailable; test skipped");
        return;
    }
    let dir = project_dir();
    let work = TempDir::new("concurrent_watchdog");
    let audit = work.0.join("audit.jsonl");

    let engine = GovernedEngine::from_dir(&dir)
        .unwrap()
        .audit_log(&audit)
        .watchdog(WatchdogConfig::default())
        .build()
        .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let ok_calls = Arc::new(AtomicU64::new(0));
    let bad_calls = Arc::new(AtomicU64::new(0));

    let threads: Vec<_> = (0..4)
        .map(|tid| {
            let eng = engine.clone();
            let stop_f = Arc::clone(&stop);
            let ok_c = Arc::clone(&ok_calls);
            let bad_c = Arc::clone(&bad_calls);
            std::thread::spawn(move || {
                let mut i = 0u64;
                while !stop_f.load(Ordering::Relaxed) {
                    i += 1;
                    if i.is_multiple_of(5) {
                        if eng
                            .call_bytes("inspect_frame", &[0, 90, 255, ((i + tid) % 250) as u8])
                            .is_ok()
                        {
                            ok_c.fetch_add(1, Ordering::Relaxed);
                        } else {
                            bad_c.fetch_add(1, Ordering::Relaxed);
                        }
                    } else if eng.call_f64_batch("score_telemetry", &[2.0, -4.0]).is_ok() {
                        ok_c.fetch_add(1, Ordering::Relaxed);
                    } else {
                        bad_c.fetch_add(1, Ordering::Relaxed);
                    }
                    std::thread::sleep(Duration::from_micros(250));
                }
            })
        })
        .collect();

    std::thread::sleep(Duration::from_millis(50));
    let v2_src = std::fs::read_to_string(dir.join("v2.iris")).unwrap();
    let p2 = engine.propose(&v2_src).unwrap();
    assert_eq!(p2.generation, 2);

    std::thread::sleep(Duration::from_millis(50));
    let trap_src = std::fs::read_to_string(dir.join("candidates/panicking.iris")).unwrap();
    let p3 = engine.propose(&trap_src).unwrap();
    assert_eq!(p3.generation, 3);

    let trap_err = engine
        .call_typed::<PacketInput<'_>, PacketOutput>(
            "classify_packet",
            &PacketInput {
                payload: "MALFORMED_0DAY",
            },
        )
        .unwrap_err();
    assert!(
        matches!(
            trap_err,
            GovernError::LiveTrap {
                generation: 3,
                auto_rolled_back_to: Some(2),
                ..
            }
        ),
        "unexpected error: {trap_err}"
    );
    assert_eq!(engine.generation(), 2);

    std::thread::sleep(Duration::from_millis(50));
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }

    assert_eq!(bad_calls.load(Ordering::Relaxed), 0);
    let metrics = engine.metrics();
    assert!(ok_calls.load(Ordering::Relaxed) >= 100);
    assert!(metrics.calls_total >= 100);
    assert_eq!(metrics.active_generation, 2);
    assert!(metrics.traps_total >= 1);
    assert!(metrics.auto_rollbacks_total >= 1);
    assert!(engine
        .metrics_prometheus()
        .contains("iris_govern_auto_rollbacks_total 1"));
    assert!(engine.verify_audit_log().unwrap().verified);
}

#[test]
fn os_sandboxed_live_execution_appcontainer() {
    if !NativeSandbox::detect().availability().is_enforced() || !is_orc_jit_available() {
        eprintln!("enforced OS sandbox or ORC unavailable; sandbox test skipped");
        return;
    }
    let dir = project_dir();
    let work = TempDir::new("os_sandbox");
    let engine = GovernedEngine::from_dir(&dir)
        .unwrap()
        .audit_log(work.0.join("audit.jsonl"))
        .os_sandbox(ResourceLimits::default())
        .build()
        .unwrap();

    let r1 = engine
        .call_typed::<PacketInput<'_>, PacketOutput>(
            "classify_packet",
            &PacketInput { payload: "ok" },
        )
        .unwrap();
    assert_eq!(r1.generation, 1);
    assert_eq!(r1.value.ver, 1);
    assert_eq!(r1.value.seen, 1);

    let v2_src = std::fs::read_to_string(dir.join("v2.iris")).unwrap();
    let p2 = engine.propose(&v2_src).unwrap();
    assert_eq!(p2.generation, 2);

    let r2 = engine
        .call_typed::<PacketInput<'_>, PacketOutput>(
            "classify_packet",
            &PacketInput {
                payload: "CMD_INJECT",
            },
        )
        .unwrap();
    assert_eq!(r2.generation, 2);
    assert_eq!(r2.value.ver, 2);
    assert_eq!(r2.value.decision, "BLOCK");
    assert_eq!(r2.value.seen, 2);

    let trap_src = std::fs::read_to_string(dir.join("candidates/panicking.iris")).unwrap();
    let p3 = engine.propose(&trap_src).unwrap();
    assert_eq!(p3.generation, 3);

    let err = engine
        .call_typed::<PacketInput<'_>, PacketOutput>(
            "classify_packet",
            &PacketInput {
                payload: "MALFORMED_0DAY",
            },
        )
        .unwrap_err();
    assert!(matches!(
        err,
        GovernError::LiveTrap {
            auto_rolled_back_to: Some(2),
            ..
        }
    ));
    assert_eq!(engine.generation(), 2);

    let r_after = engine
        .call_typed::<PacketInput<'_>, PacketOutput>(
            "classify_packet",
            &PacketInput { payload: "ok" },
        )
        .unwrap();
    assert_eq!(r_after.generation, 2);
    assert_eq!(r_after.value.ver, 2);
}
