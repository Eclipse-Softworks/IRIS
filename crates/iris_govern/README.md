# `iris-govern`

**Drop-in Rust runtime for zero-downtime live policy hot-swapping, AI self-repair, and automatic watchdog rollback.**

You do **not** need to rewrite your service—or adopt a new programming language—to get safe live code updates. `iris-govern` embeds inside any Rust service as a standard crate so operators or LLM agents can hot-swap native LLVM ORC JIT policy logic (packet filters, fraud rules, feature logic, routing laws) at runtime while the engine statically forbids arbitrary I/O/FFI, enforces a SHA-256-pinned executable safety constitution, preserves top-level state across swaps, and auto-rolls back if a promoted generation ever traps on live traffic.

---

## Measured Performance & Verified Guarantees

Measured in release mode on Windows 11 (`x86_64`, 4 concurrent worker threads) via [`examples/live_waf_server.rs`](examples/live_waf_server.rs) — bounds and runtime requirements are stated directly next to each metric:

| Capability | Grade | Measured Result / Evidence | Limits & Bounds |
|---|---|---|---|
| **Parallel LLVM ORC JIT `call_bytes` Throughput** | **Verified** | **`552,055 req/s`** across 4 threads (`20,000` calls in `0.036s`; **`p50 = 6 us`**, **`p99 = 16 us`**, `0` errors). | Measured on 4-byte frames on local in-process `GovernedEngine` (LLVM ORC JIT required; no cross-process IPC). |
| **Live 4-Thread Hot-Swap + AI Repair (`propose_with_repair`)** | **Verified** | Rejected draft #1 at Gate 1 (`LanguageSafety`), rejected draft #2 at Gate 5 (`SafetyConstitution`), promoted `v2` (`packets_seen` carried) while 4 live threads completed **`11,890` concurrent calls with `0` dropped/unexpected errors**. | Policy state handoff preserves scalar/carriable top-level `var` types matching between generations; incompatible type changes fail Gate 2. |
| **Zero-Day Hardware Trap Isolation & Auto-Rollback** | **Verified** | Promoted `v3` containing a latent runtime panic, injected trigger payload -> intercepted cleanly (`LiveTrap { generation: 3, auto_rolled_back_to: Some(2) }`), watchdog automatically rolled back to Gen 2 with state preserved (`seen=2973`). | Requires hardware/OS trapping support (Windows VEH / POSIX `sigaction`) in `iris_call_trapped` or `.os_sandbox(...)`. |
| **OS-Sandboxed Execution (`.os_sandbox`)** | **Verified** | `os_sandboxed_live_execution_appcontainer` passes baseline calls, `v2` promotion, `v3` trap interception, and rollback back to Gen 2 inside enforced Windows AppContainer workers. | Verified on Windows AppContainer; Linux Landlock/seccomp and macOS Seatbelt are present in `iris::sandbox` but untested on this Windows host. |
| **Tamper-Evident Audit & HMAC Checkpoints** | **Verified** | 27-record SHA-256 hash chain verified in `live_waf_server`; cross-domain HMAC-SHA256 checkpoint + mirror verified in `propose_with_repair_rollback_and_hmac_audit_checkpoint`. | Tamper-evident against single-domain edits; attacker with write access to both log and external checkpoint domain can rewrite both. |

---

## 15-Line Rust Quickstart

```rust
use iris_govern::{GovernedEngine, WatchdogConfig};
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
struct Req<'a> { payload: &'a str }

#[derive(Deserialize)]
struct Verdict { decision: String, hmac: String, seen: i64, ver: i64 }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let engine = GovernedEngine::from_dir("projects/defense_edge_agent")?
        .audit_log("target/govern_audit.jsonl")
        .watchdog(WatchdogConfig::default())
        .build()?;

    let out = engine.call_typed::<Req<'_>, Verdict>("classify_packet", &Req { payload: "PING" })?;
    println!("gen={} decision={} seen={}", out.generation, out.value.decision, out.value.seen);
    Ok(())
}
```

### Bounded AI Self-Repair Loop (`propose_with_repair`)

```rust
let prompt = engine.llm_system_prompt(); // send exact manifest, ABIs, state contract & constitution SHA-256 to your LLM
let initial_draft = ask_llm(&prompt);

let outcome = engine.propose_with_repair(&initial_draft, 3, |feedback| {
    // Rejections at Gate 1 (unsafe I/O/FFI), Gate 5 (constitution violation), or Gate 6 (canary regression)
    // never touch the live JIT generation and return structured feedback for retry:
    Some(ask_llm(&format!(
        "Candidate rejected at {:?}: {}. Fix while obeying constitution {}.",
        feedback.failed_gate, feedback.detail, feedback.constitution_sha256
    )))
})?;
```

---

## The Seven Verification Gates

Every `engine.propose(candidate)` or `engine.propose_with_repair(...)` must pass sequentially before touching live traffic:

1. **`language_safety`** — Full compiler check + strict effect checking + safe-subset reachability (blocks `std.fs`, `std.net`, `std.ffi`, `std.process`, `std.http`, `std.evolve`).
2. **`resource_and_abi`** — Byte/function/block/IR limits, exact manifest ABI signature check, and state-variable handoff compatibility.
3. **`deterministic_tests`** — Repeated deterministic execution of `test_program` and all canary scenarios in a bounded interpreter.
4. **`transaction_rollback`** — Speculative `test_transaction_rollback` probe verifies clean speculative revert.
5. **`safety_constitution`** — Executable SHA-256-pinned `constitution.iris` validates every canary step (and continues validating live `call_json` / `call_typed` outputs).
6. **`shadow_canary`** — Shadow replay against active generation confirms candidate improves scenario accuracy cleanly.
7. **`verified_activation`** — Live state snapshot/handoff and atomic generation lease switch in LLVM ORC JIT (and optional OS sandbox worker).

---

## Run Tests, Docs, Lints & Live HTTP Server

```powershell
# Zero-warning lints, docs, doctest, and 4 integration tests
cargo clippy -p iris-govern --all-targets --no-deps -- -D warnings
cargo doc -p iris-govern --no-deps
cargo test -p iris-govern -- --nocapture

# High-throughput 4-thread benchmark + AI repair + 0-day trap auto-rollback demo
cargo run --release -p iris-govern --example live_waf_server

# Live multi-threaded HTTP/1.1 WAF server (POST /classify, /inspect, /upgrade, /rollback; GET /metrics, /health)
cargo run --release -p iris-govern --example live_waf_server -- --serve 127.0.0.1:8090
```
