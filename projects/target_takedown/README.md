# IRIS Aegis Target Takedown — Governed C4ISR Edge Autonomy Showcase

**IRIS Aegis Target Takedown** (`projects/target_takedown`) is an edge tactical perception, Rules-of-Engagement (ROE) governance, and cryptographically attested C2 reference system written in IRIS. It integrates real-time computer vision & ONNX neural pose tracking (`std.ui*` + `iris_ui_host`), live 7-gate self-evolving ROE policy enforcement (`std.evolve` + SHA-256-pinned executable `.iris` constitution), hardware-backed/RFC-validated telemetry cryptography (`std.crypto`), mutually authenticated network transport (`std.net` `rustls` mTLS), non-blocking async HTTP/1.1 C2 uplink (`std.http`), and hosted HTTP/2 + mTLS + OS-sandboxed evolution (`iris evolve-serve`).

> **Scope & Safety Framing:** Engagement actions operate strictly within the simulated tactical viewport / CV tracker with human-on-the-loop ROE confirmation (`operator_confirm`), hard constitutional vetoes against friendly, occluded, low-confidence, or unconfirmed tracks, and cryptographic chain-of-custody on every authorization decision.

---

## C4ISR & Governed Autonomy Architecture

```mermaid
flowchart LR
    CAM["Webcam / Synthetic Sensor\nYOLOv8n-Pose ONNX / CV"] --> TRK["Damped Kalman + 16-D Re-ID\n(vision.iris + async_diag.iris)"]
    TRK --> UI["Tactical HUD & 4-Tab Fire Control\n(hud.iris + main.iris)"]
    UI -- "ENGAGE / Auto-Takedown" --> GOV["Governed ROE Host (std.evolve)\n(governance.iris)"]
    GOV -- "Gate 1-7 + Live Check" --> CONST["SHA-256-Pinned Constitution\n(roe_policy/constitution.iris)"]
    GOV -- "Authorized + HMAC-SHA256" --> CRY["Mission Chain-of-Custody (std.crypto)\nEd25519 + HKDF + ChaCha20-Poly1305"]
    CRY -- "Non-blocking Async POST" --> C2["Remote C2 Telemetry Collector\n(c2_sync_envelope)"]
    CRY -- "Mutually Authenticated TLS" --> MTLS["mTLS Tactical Peer\n(std.net tls_connect + SHA-256 pin)"]
    GOV -. "Hosted Fleet Gateway" .-> SERVE["iris evolve-serve\nHTTP/2 ALPN h2 + mTLS + Watchdog + AppContainer"]
```

---

## Evidence-Graded Capability Matrix

Every claim below cites its direct verification artifact alongside platform bounds:

| Capability | Grade | Verified Behavior & Evidence | Bounds & Platform Limits |
|---|---|---|---|
| **Live Vision, ONNX Pose & 60 FPS Tactical HUD** | **Verified** | Runs desktop UI (`iris_ui_host` + `tiny-skia`), headless PNG rendering (`--headless-snapshot`, verified `\x89PNG` > 5 KB in `tests/target_takedown_defense.rs`), and 300-frame benchmark (`--eval`: 100.0% occlusion ID consistency, 100.0% Re-ID, RMSE 4.6 px, IoU 0.7, 0 leaked async tasks, ALL GATES PASS). | CPU `tiny-skia` rasterizer (no GPU acceleration); ONNX neural pose requires `onnxruntime` + exported model (`models/yolov8n-pose.onnx`); Windows host verified (`macOS`/`Linux` desktop bundling untested here). |
| **Governed ROE Self-Evolution (`std.evolve`)** | **Verified** | Embedded `iris_evolve_host` + interpreter `evolve_store` enforce executable SHA-256-pinned `roe_policy/constitution.iris` both at Gate 5 promotion and on live `evolve_call`. Tested across `test_governed_roe_evolution_and_constitution` & `--defense-self-test`: blocks friendly/occluded/low-confidence/unconfirmed targets, rejects `candidates/rogue_roe.iris` at Gate 5 (`safety_constitution`), hot-swaps `v1.iris -> v2.iris` with state carry, rolls back `v2 -> v1`, and verifies SHA-256 audit log (`evolve_audit_verify`). | Standalone native binaries require `iris_evolve_host.dll` / `.so` (`IRIS_EVOLVE_LIB`); if absent, the coordinator fails closed (`active = false`, `FAIL_CLOSED` denies engagements). Gate 5 + live checks run candidate/constitution IR cleanly without external I/O. |
| **Cryptographic Chain-of-Custody (`std.crypto`)** | **Verified** | Ephemeral per-mission Ed25519 signing keys (`ed25519_generate_keypair`), OS CSPRNG 12/16-byte salts/nonces (`random_bytes_hex`), HKDF-SHA256 subkeys (`hkdf_sha256_hex`), ChaCha20-Poly1305 AEAD envelope sealing + tamper-rejection check (`aead_seal`/`aead_open`), and rolling HMAC-SHA256 ledger (`hmac_sha256_hex`), verified in `test_mission_crypto_aead_ed25519_and_c2` and `target_takedown_native_binary_c2_and_headless_snapshot`. | Keys are ephemeral per-mission unless persisted externally; AEAD requires exact 32-byte key (64 hex chars) and 12-byte nonce (24 hex chars). |
| **Non-Blocking Async HTTP/1.1 C2 Uplink (`std.http`)** | **Verified** | `c2_post_envelope_async` uses `http_post_async` over non-blocking `std.net` async sockets (`tcp_connect_async`, `tcp_write_async`, `tcp_read_async`), verified against in-process async listener (`test_mission_crypto_aead_ed25519_and_c2`) and external collector in `target_takedown_native_binary_c2_and_headless_snapshot` (`c2_sent=1`, HTTP 200, full Ed25519/AEAD JSON envelope validated). | `http_post_async` supports `http://` URLs; use `std.net` `tls_connect` or front with `iris service-daemon` for TLS/HTTPS links. |
| **Native `rustls` mTLS Peer Exchange (`std.net`)** | **Verified** | `c2_mtls_exchange` exposes mutual TLS client authentication and peer certificate SHA-256 fingerprint extraction (`tls_connect`, `tls_peer_cert_sha256`, `iris_net_tls.dll`). Underlying native TLS/mTLS transport verified in `tests/std_net_tls.rs`. | Standalone binaries require `iris_net_tls.dll` / `.so` (`IRIS_TLS_LIB`). |
| **HTTP/2 ALPN `h2` + mTLS + Watchdog Rollback (`iris evolve-serve`)** | **Verified** | `target_takedown_roe_http2_mtls_and_watchdog_rollback` serves `roe_policy/` over native RFC 9113 HTTP/2 + mTLS + split data/admin listeners + `ControlPlaneAuth::And([MtlsPinned, Ed25519])` + HMAC audit checkpoints + live watchdog: rejects unauth data-plane admin calls (403), serves multiplexed `bytes_v1` + `batch_f64_v1` + `json_v1` streams, rejects `rogue_roe.iris` (409 `safety_constitution`), hot-swaps to `v2.iris` cleanly, traps `candidates/zero_day_trap.iris` (`FAULT_TRIGGER` -> 500) and auto-rolls back to Gen 2 (`iris_evolve_auto_rollbacks_total 1`). | Evaluated on localhost IPv4 PKI generated with `rcgen`; no hardware HSM PKI tested. |
| **OS-Sandboxed Live Workers (`--live-sandbox`)** | **Verified** | `target_takedown_roe_live_sandbox_appcontainer` runs `roe_policy/` inside enforced OS-sandboxed workers (Windows AppContainer) and verifies baseline Gen 1 `ENGAGE`, Gate 5 rejection of `rogue_roe.iris`, and live promotion to `v2.iris` (`priority: "HIGH"`). | Enforced AppContainer sandbox verified on Windows 11; Linux seccomp/rlimit isolation is Present in `src/sandbox/` but unexecuted on this Windows host. |
| **Deterministic Zero-Leak Runtime** | **Verified** | `memory_leaks::target_takedown_strict_ownership_zero_leaks` runs all 6 `.iris` tests (`iris --strict-ownership test projects/target_takedown/main.iris`) with `IRIS_LEAK_CHECK=1`: **6 passed; 0 failed; 0 leaks**. | `iris build --strict-ownership` currently enforces stricter non-`Copy` move checking on `std.ui`'s shared `UiTree` handle in UI layout helpers (`build_header`), so standalone native builds use `iris build projects/target_takedown/main.iris` while `--strict-ownership test` + `check` verify all runtime paths. |

---

## Project Layout

- `main.iris` — Desktop/headless C4ISR application, 4-tab right sidebar (`Controls`, `Eval`, `Gov/ROE`, `C2/Crypto`), CLI modes (`--defense-self-test`, `--eval`, `--headless-snapshot`, `--c2-url`, `--audit-path`, `--probe-camera`), and 6 unit/integration `.iris` tests.
- `governance.iris` — Embedded `std.evolve` ROE coordinator wrapper, `bytes_v1` / `batch_f64_v1` / `json_v1` gateway dispatch, state-carrying upgrade/rollback, and SHA-256 audit verification.
- `crypto_c2.iris` — Per-mission Ed25519 identity, HKDF-SHA256 subkeys, ChaCha20-Poly1305 AEAD packet sealing, HMAC-SHA256 rolling ledger, async HTTP/1.1 C2 uplink (`std.http`), and `rustls` mTLS exchange (`std.net`).
- `hud.iris` — Tactical HUD overlay including bottom live defense assurance bars (`ROE GEN`, `CONST SHA256`, `AUDIT OK`, `ED25519`, `AEAD` packet count, active ROE decision/priority).
- `vision.iris`, `eval.iris`, `async_diag.iris`, `host_bridge.iris` — YOLOv8n-pose ONNX + damped Kalman tracker, 16-D opponent-color Re-ID gallery, bounded frame queue/task supervisor, and 5-metric evaluator.
- `roe_policy/` — Deployable `iris-evolution-program/2` policy package (`program.json`, `constitution.iris`, `v1.iris`, `v2.iris`, `scenarios.json`, `candidates/rogue_roe.iris`, `candidates/zero_day_trap.iris`).

---

## Verified Quickstart Commands (Windows PowerShell)

```powershell
# 1. Build runtime DLLs and IRIS compiler
cargo build -p iris_evolve_host -p iris_net_tls -p iris_ui_host
cargo build --bin iris

# 2. Point runtime loader to built host libraries (or place next to executable)
$env:IRIS_EVOLVE_LIB = "$PWD\target\debug\iris_evolve_host.dll"
$env:IRIS_TLS_LIB    = "$PWD\target\debug\iris_net_tls.dll"

# 3. Run all 6 IRIS tests (vision, eval, async, neural pose, governed ROE, Ed25519/AEAD/C2)
.\target\debug\iris.exe --strict-ownership test projects\target_takedown\main.iris

# 4. Run full-stack Rust defense integration tests (HTTP/2 mTLS, watchdog rollback, AppContainer, native binary + async C2 + PNG)
cargo test --test target_takedown_defense -- --nocapture

# 5. Run strict-ownership memory leak check
cargo test --test memory_leaks target_takedown -- --nocapture

# 6. Run standalone governed-ROE + crypto self-test / 300-frame eval / interactive desktop GUI
.\target\debug\iris.exe run projects\target_takedown\main.iris -- --defense-self-test
.\target\debug\iris.exe run projects\target_takedown\main.iris -- --eval
.\target\debug\iris.exe run projects\target_takedown\main.iris
```
