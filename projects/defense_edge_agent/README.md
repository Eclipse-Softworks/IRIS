# Defense Edge Agent (`palantir_defense_edge_agent`)

Reference prototype of a self-upgrading, constitutionally governed defense edge data pipeline built natively in IRIS without external reverse proxies or wrapper supervisors.

## Architecture

- **Data Plane (`BytesV1`, `BatchF64V1`, `JsonV1`)**:
  - `inspect_frame` (`bytes_v1`, `parallel`) — lossless binary frame transform (`list<i64> -> list<i64>`).
  - `score_telemetry` (`batch_f64_v1`, `parallel`) — concurrent batched sensor telemetry scoring (`list<f64> -> list<f64>`).
  - `classify_packet` (`json_v1`, `exclusive`) — stateful signature classifier emitting native `hmac_sha256_hex` (`std.crypto`) alert attestations.
- **Safety Governance**:
  - **7-Gate Verification**: All upgrades pass AST/type/effect verification (`compile_candidate`), safe-subset & deterministic-builtin verification (`Gate 2`), resource/ABI checks (`Gate 3`), repeatable tests & transaction probe (`Gate 4`/`Gate 6`), SHA-256-pinned executable IRIS constitution `constitution.iris` (`Gate 5`), shadow-canary scenario error reduction against `scenarios.json` (`Gate 4`), and verified ORC/worker activation (`Gate 7`).
  - **Production Plane Separation**: Supports native `rustls` TLS/mTLS, persistent HTTP/1.1 Keep-Alive across hot-swaps, split admin listener, Ed25519 + mTLS-pinned control-plane authentication with nonce replay protection, HMAC-SHA256 audit checkpoints, and optional `--live-sandbox` OS-isolated worker processes.
  - **Live Fault Isolation & Auto-Rollback**: Recoverable ORC traps and worker aborts return HTTP 500 and trigger automatic watchdog rollback to the prior healthy generation carrying live `packets_seen` state back.

##Files

- [program.json](program.json) — `iris-evolution-program/2` manifest
- [constitution.iris](constitution.iris) — executable safety constitution checked at promotion & live traffic
- [v1.iris](v1.iris) — baseline agent (detects `SQLI`)
- [v2.iris](v2.iris) — upgraded agent (detects `SQLI` and `CMD_INJECT`)
- [candidates/unsafe_policy.iris](candidates/unsafe_policy.iris) — rejected at Gate 5 (`safety_constitution`)
- [candidates/panicking.iris](candidates/panicking.iris) — passes offline gates, traps on `MALFORMED_0DAY` to exercise live watchdog auto-rollback
- [scenarios.json](scenarios.json) — shadow-canary comparison suite

## Verification

Run the end-to-end defense edge suite (mTLS + Keep-Alive + Ed25519 control plane + `--live-sandbox`):

```powershell
cargo test --test defense_edge_agent -- --nocapture
```
