# Governed Software Evolution

IRIS 1.0.0-rc1 supports a deliberately bounded self-evolution contract for
software-only policy functions:

```iris
def policy(input: i64) -> i64
```

This is the recommended promotion mechanism. A trusted host supplies the
baseline, canary expectations, resource policy, and pinned constitution.
Candidate code cannot rewrite those inputs.

IRIS also exposes a separate, explicitly unsafe unrestricted authority for
hosts whose purpose is autonomous whole-program replacement. It is not a mode
or flag on the governed coordinator and cannot weaken these seven gates.

## Seven mandatory gates

1. **Language safety** — the complete parser/type/borrow/effect/SSA pipeline
   succeeds, strict effect checking is enabled, and reachable promoted code is
   checked against the RC safe subset.
2. **Resources and ABI** — source bytes, function count, block count, and
   instruction count remain below configured limits; the function ABI is exactly
   `(i64) -> i64` and matches the active generation.
3. **Deterministic tests** — named zero-argument tests return `0` repeatedly.
   Candidate tests run in the bounded interpreter, so an assertion failure or
   step/depth exhaustion is a rejected candidate rather than a host abort.
4. **Transactional rollback** — `test_transaction_rollback()` must return `0`
   after demonstrating that speculative state was restored.
5. **Safety constitution** — SHA-256 pins trusted constitution bytes. A host
   callback evaluates every candidate input/output pair outside candidate code.
6. **Shadow canary** — baseline and candidate run on identical cases. Promotion
   requires a configured number of improved cases and lower aggregate absolute
   error. With a [judge](#judging-by-the-result) both also solve fresh tasks that
   the candidate cannot know, and the candidate must do better there, too.
7. **Verified activation** — LLVM ORC materializes the candidate, verifies its
   symbol/ABI, and atomically installs a new lease-safe generation.

Post-activation observations carry the generation they observed. A violation
uses generation-conditional rollback, so stale telemetry cannot roll back a
newer deployment. A version whose results are worse than those of the version
before it is undone as well: see [after the swap](#after-the-swap).

## Judging by the result

The given cases stay the same for every candidate, so a candidate can learn them
by heart. One that did passes gate 6 with a perfect score and does anything at all
elsewhere. So give the gates a *judge* (since rc6): a small program that sets tasks
and says how well they went.

```iris
// Tasks: triple a number that nobody saw before.
record World { asked: i64, off: f64, done: bool }

def begin(seed: i64) -> World { return World { asked: seed % 601 - 300, off: 0.0, done: false } }
def observe(w: World) -> i64 { return w.asked }
def advance(w: World, answer: i64) -> World {
    return World { asked: w.asked, off: abs((answer - 3 * w.asked) to f64), done: true }
}
def done(w: World) -> bool { return w.done }
def cost(w: World) -> f64 { return w.off }
```

```text
iris evolve ... --judge judge.iris [--judge-sha256 <sha256>] [--trials 16]
```

- **Fresh and secret.** For each candidate the operating system gives a new seed,
  and every trial gets a number from it. The seed goes into the audit log
  (`--trial-seed` repeats those trials), but not into the reason that the candidate's
  author gets.
- **The result counts.** `observe` and `advance` take turns until `done`, so a task
  can be a whole drive or conversation. `cost` measures what came of it: a distance, a
  loss, the time it took. 0 is perfect, and it must not be negative.
- **Same tasks for both.** The running version and the candidate solve the same
  ones. The candidate must save at least 1 % of the total cost, win more trials than
  it loses, and have no disaster: a trial that costs more than any did before, and more
  than twice what the same task cost the running version.
- **The rules hold there, too.** One answer in a trial that the constitution rejects
  refuses the candidate.

The judge is trusted: it needs no effect clauses and may use `std.json`. It
must not reach the outside world or keep a top-level `var`, or the two
versions would not get the same task. It works with every kind of candidate:

| Candidate | `observe` returns | `advance` takes |
| --- | --- | --- |
| `i64` | `i64` | `i64` |
| `f64:N` | `list<f64>` with N numbers | `f64` |
| `record` | the policy's input record, with the same fields | its output record |
| a program | a record with `gateway: str` and `input: str` (JSON) | the reply, `str` |

`iris evolve`, `evolve-search --promote` and `evolve-serve` take `--judge`. Without
it they say that the candidate is known only by the given cases, and the evidence of
gate 6 reads "no fresh trials". `evolve-live` needs no judge, because its plant shows
where a controller gets. In a program it is `evolve_judge` of `std.evolve`, and in Rust
`EvolutionCoordinator::with_judge` and `ProgramCoordinator::set_judge`. An example is
[`projects/autonomous_evolution_lab/judge.iris`](../projects/autonomous_evolution_lab/judge.iris).

A judge is only as good as its tasks: what they leave out can still get worse.

### After the swap

A version can pass every gate and still do worse in service.

- **`iris evolve-live`** lets the controller that was replaced drive a copy of the
  plant beside the real one. For each new target both start from the same place. When
  the real one falls clearly behind, the swap is undone. How far a controller may fall
  behind for a while is taken from its own trials.
- **`iris evolve-serve`** compares costs. A judge with
  `def rate(gateway: str, input: str, reply: str) -> f64` gives each live reply one.
  Whoever learns of the result later can report it with
  `POST /outcome` and `{"cost": 12.5, "generation": 3}` (the reply to a call names its
  generation). It takes at least 8 costs before and 8 after the swap. The upgrade is
  undone when the mean is more than 1.25 times what it was and the difference is more
  than chance (four standard errors). State is carried back, as with any rollback.
- **`std.evolve`** has `evolve_report` for the same purpose.

Every undo is in the audit log with its reason. A service cannot tell a worse
version from harder work: when the requests themselves change right after an
upgrade, it may be undone without fault. `--no-watchdog` and, for `evolve-live`,
`--no-result-watch` turn this off.

## Audit model

Every candidate, gate, promotion, observation, and rollback is appended as
canonical JSONL. Each record includes the SHA-256 of the preceding record and is
flushed with `sync_data`. The API has no clear/rewrite operation.

The chain is tamper-evident, not tamper-proof. The CLI requires a separately
named `--audit-head` checkpoint, verifies it before promotion, and advances it
after every durable append. A non-empty log without its checkpoint fails closed.
Place the checkpoint in a different trust domain from the JSONL file if the
threat model includes an actor who can rewrite the audit directory.

## CLI

The complete runnable example is
[`projects/autonomous_evolution_lab`](../projects/autonomous_evolution_lab/README.md).
The core command is:

```text
iris evolve \
  --baseline baseline.iris \
  --candidate candidate.iris \
  --cases cases.json \
  --constitution constitution.txt \
  --constitution-sha256 <lowercase-sha256> \
  --audit evolution-audit.jsonl \
  --audit-head /protected/iris/evolution-audit.head.json \
  --min-output=-1000 \
  --max-output 1000
```

Canary cases are a JSON array:

```json
[
  { "input": 1, "expected": 3 },
  { "input": 4, "expected": 12 }
]
```

`--abi` selects the policy's host ABI:

| ABI | Signature | Canary case |
| --- | --- | --- |
| `i64` (default) | `def policy(x: i64) -> i64` | `{ "input": 1, "expected": 3 }` |
| `f64:N` | `def policy(a: f64, ..., n: f64) -> f64`, N = 1..8 | `{ "inputs": [0.5, 1.0], "expected": -0.9 }` |
| `record` | `def policy(s: In) -> Out`, both records of `f64`/`i64`/`bool` fields | `{ "input": {"position": 1.0, "step": 3}, "expected": {"force": -1.5, "brake": false} }` |

For `record`, `--min-output`/`--max-output` bound every numeric output field
and `--bound FIELD=MIN:MAX` (repeatable) bounds one field; a non-finite `f64`
field always fails the constitution. Record policies are validated in the
interpreter (`--validate sandbox` refuses them for now) and cannot claim
`--require-allocation-free`, because the returned record is heap-allocated. A
promoted record policy is served natively through
`HotSwapLease::call_record`.

### Whole programs (`iris evolve --manifest`)

A program with several gateways and its own state is promoted the same way,
judged by scenarios instead of canary cases:

```text
iris evolve \
  --manifest program.json \
  --scenarios scenarios.json \
  --baseline baseline.iris \
  --candidate candidate.iris \
  --constitution constitution.txt \
  --constitution-sha256 <lowercase-sha256> \
  --audit evolution-audit.jsonl \
  --audit-head /protected/iris/evolution-audit.head.json \
  --min-output=-1000 --max-output 1000
```

`program.json` is an `iris-evolution-program/2` manifest naming each gateway,
its function and its ABI (`json_v1` `(str) -> str`, `command_v1` `() -> i64`,
`scalar_i64_v1` `(i64) -> i64`). A scenario starts from the program's initial
state, optionally overridden by name, and calls gateways in order:

```json
[
  { "name": "resumed", "state": { "count": 3, "total": 30.0 },
    "steps": [
      { "gateway": "mean", "expected": 10 },
      { "gateway": "status", "input": {}, "expected": { "count": 3 } }
    ] }
]
```

A `json_v1` gateway receives `input` as JSON text and its reply is compared as
JSON: numbers by distance, anything else exactly. The program's required test
is `test_program` unless `--test NAME` (repeatable) says otherwise; the
rollback probe is `test_transaction_rollback`. Every number in every result
must lie within `--min-output`/`--max-output`.

Program state is declared with `var` at the top level
(`var count: i64 = 0`). At activation the coordinator reads the live
generation's state and writes every variable the candidate also declares, with
the same type, into the new generation before the atomic switch; new variables
start at their initial value and removed ones are dropped. Changing a
variable's type is refused at the resource-and-ABI gate (rename it to start
fresh), and so is changing what that type is made of. Handoff carries numbers,
text, lists, maps, options, results, tuples, fixed arrays, records and choices, in
any combination, and what an `atomic` or a `mutex` holds. A variable with a
function, a `dyn`, a channel, a task, a tensor or a record that has `Drop` in it
starts afresh, and the receipt names it. A scenario can set state of these types
as JSON, which is also how the service shows it: a record or a map with text keys is
an object, a list or a tuple an array, `none` is `null`, and a choice is `"Name"`
or `{"Name": [...]}`. `ProgramCoordinator::rollback` returns
to the replaced generation with the state it had when it was replaced;
`rollback_carrying_state` takes the live values back with it.

### Automated Evolutionary Search (`iris evolve-search`)

IRIS provides a built-in genetic programming engine to search for optimal code genomes autonomously:

```text
iris evolve-search \
  --baseline baseline.iris \
  --cases cases.json \
  --generations 30 \
  --pop-size 50 \
  --mutation-rate 0.3 \
  --crossover-rate 0.7 \
  --parsimony-weight 0.001 \
  --out-candidate candidate_evolved.iris \
  --promote \
  --constitution constitution.txt \
  --constitution-sha256 <lowercase-sha256> \
  --audit evolution-audit.jsonl \
  --audit-head /protected/iris/evolution-audit.head.json
```

With `--abi f64:N` the search evolves control laws over N `f64` inputs
(cases as for `iris evolve --abi f64:N`). It seeds the population with the
least-squares affine law, scores each tree under linear scaling (the search
finds the shape of a law; its gain and offset are fitted), polishes the
leading trees' constants each generation, and renders the winner as pure
scalar arithmetic, so it can be promoted with the allocation-free proof.
Protected division, `sqrt(abs(x))` and an `exp`-based `tanh` keep every
expression finite on finite inputs. The winner still passes the same seven
gates as any hand-written candidate: the search proposes, the gates decide.

Key options:
- `--abi i64|f64:N`: Integer genomes (default) or float control laws.
- `--generations <N>` & `--pop-size <N>`: Control the evolutionary search horizon.
- `--mutation-rate <float>` & `--crossover-rate <float>`: Control genetic operator frequencies.
- `--parsimony-weight <float>`: Applies multi-objective pressure against AST node bloat.
- `--out-candidate <path>`: Saves the discovered genome as compile-ready IRIS source code.
- `--promote`: Automatically evaluates the winning candidate through the seven coordinator gates and hot-swaps it.

### A controller that evolves while it runs (`iris evolve-live`)

`iris evolve-live` keeps a control loop running while its controller is
replaced. The plant and every controller are IRIS:

```text
iris evolve-live --plant plant.iris --baseline baseline.iris \
  --candidate a.iris --candidate b.iris [--search --seed 7] \
  --cases cases.json --constitution constitution.txt --constitution-sha256 <sha256> \
  --audit audit.jsonl --audit-head audit.head.json \
  --min-output=-10 --max-output 10 --setpoints 1,5,-2,3 --hold 8 --offer-every 4 \
  [--model model.iris] [--trials 16] [--require-allocation-free] [--realtime]
```

Each control period the loop leases the active generation of
`policy(error: f64, velocity: f64) -> f64` and steps `plant(PlantInput) ->
PlantState` (f64 fields `position, velocity, force, dt` in,
`position, velocity` out), which is served natively through the record ABI.
Candidates are offered every `--offer-every` simulated seconds and must pass
the seven gates before they are swapped in between two steps. With
`--search`, a float search runs on a worker thread; its winner jumps the
queue, followed by the same law kept within the rating (in simulated time the loop waits for it at the first offer point, so
the run is reproducible; with `--realtime` it is offered whenever it
finishes). A promoted generation whose force leaves the
`--min-output`/`--max-output` rating is rolled back in that step through the
coordinator's generation-conditional rollback, and the step is recomputed
with the restored generation; the baseline saturates instead.

As part of gate 6 each candidate drives a copy of the plant in `--trials` fresh
trials, from a random place and speed to a random target within the range of the
setpoints, and must get there better than the running controller. A plant that acts on
the outside world, such as a robot, cannot be copied: give a model of it with
`--model`, with the same `plant` function but only calculation in it. Without one the
run says that there are no fresh trials and no watch on the result. The run ends
with a per-setpoint table and a verified audit chain. The library form is
`iris::evolution::live::run_live`. Worked example:
[projects/evolving_cart_controller](../projects/evolving_cart_controller/README.md);
covered by `tests/evolve_live_cli.rs`.

### A service upgraded while it serves (`iris evolve-serve`)

`iris evolve-serve` hosts a whole program, as `iris evolve --manifest`
describes it, over HTTP/1.1 Keep-Alive and native RFC 9113 HTTP/2 (`ALPN "h2"`
plus cleartext `h2c` prior knowledge) with native `rustls` TLS/mTLS support,
and promotes new versions of it in place without dropping client sockets:

```text
iris evolve-serve --manifest program.json --baseline v1.iris \
  --scenarios scenarios.json --constitution constitution.iris \
  --constitution-sha256 <sha256> --audit audit.jsonl --audit-head audit.head.json \
  [--bind 127.0.0.1] [--port 8787] [--admin-bind 127.0.0.1 --admin-port 8788] \
  [--tls-cert srv.pem --tls-key srv.key --tls-client-ca ca.pem] \
  [--admin-hmac-key-file K | --admin-ed25519-key id:hex --admin-mtls-pin sha256] \
  [--judge judge.iris] [--live-sandbox] [--watchdog-max-traps 1] [--watchdog-max-error-rate 0.25]
```

- **Split listeners, Keep-Alive, HTTP/2 & chunked framing**: `POST /call/<gateway>`
  and `GET /health` run on the data listener over persistent HTTP/1.1 Keep-Alive
  and multiplexed RFC 9113 HTTP/2 connections (`X-Iris-Generation` / `x-iris-generation`
  response header) with RFC 7541 HPACK (static/dynamic tables and canonical
  Huffman), supporting concurrent `concurrency: "parallel"` gateways alongside
  serialized state-mutating gateways. When `--admin-port` is configured, `/upgrade`,
  `/rollback`, `/outcome`, `/status`, `/metrics`, and `/shutdown` are isolated onto the
  separate admin listener (`--allow-insecure-bind` is required for non-loopback
  binds without TLS).
- **Control-plane authentication**: Mutating admin routes accept fail-closed
  `ControlPlaneAuth` (`--admin-hmac-key-file` HMAC-SHA256, `--admin-ed25519-key`
  Ed25519 signatures, and/or `--admin-mtls-pin` SHA-256 client-cert fingerprints)
  with timestamp skew checks and an in-memory replay nonce cache.
- **Executable constitutions & live fault isolation**: `--constitution` accepts
  either declarative JSON policy rules or a SHA-256-pinned `.iris` executable
  constitution (`CompiledConstitution`) JIT-checked on Gate 5 and live traffic.
  In-process ORC calls wrap execution in `invoke_jit_trapped` (`iris_call_trapped`),
  which catches both IRIS runtime traps and OS hardware exceptions (Windows
  vectored exception handler / POSIX `sigaction` for null dereferences and
  divide-by-zero) and converts them into HTTP 500 errors instead of terminating
  the daemon; passing `--live-sandbox` executes generations out-of-process in an
  OS-sandboxed worker (`SandboxedProgramHost`, Windows AppContainer + Job limits
  with binary stdin/stdout RPC).
- **Live watchdog auto-rollback & observability**: If a promoted generation hits
  consecutive traps (`--watchdog-max-traps`) or exceeds error-rate/p99-latency
  thresholds (`--watchdog-max-error-rate`, `--watchdog-max-p99-ms`), the daemon
  automatically rolls back to the prior healthy generation carrying state back
  and emits Prometheus counters/gauges at `GET /metrics` (including
  `iris_evolve_h2_streams_total`).
- **Native stdlib integration (`std.evolve`, `std.crypto`, `std.net`)**: Both
  interpreter/compiler-hosted runs (`--emit eval`) and standalone native
  binaries loading `iris_evolve_host` (`IRIS_EVOLVE_LIB`; fail-closed when
  absent or set to `none`) can embed a 7-gate coordinator via `bring std.evolve`
  (`evolve_open`, `evolve_call`, `evolve_propose`, `evolve_rollback`,
  `evolve_generation`, `evolve_judge`, `evolve_report`, `evolve_audit_verify`,
  `evolve_close`), while evolution
  candidates importing `std.evolve` are rejected at Gate 2. Paired with pure C
  HMAC-SHA256 / HKDF-SHA256 / ChaCha20-Poly1305 / Ed25519 primitives in
  `std.crypto` and native `rustls` `TlsListener`/`TlsStream` sockets in `std.net`
  (`iris_net_tls`).

Worked examples:
[projects/self_upgrading_service](../projects/self_upgrading_service/README.md) and
[projects/defense_edge_agent](../projects/defense_edge_agent/README.md); covered
by `tests/evolve_serve.rs`, `tests/evolve_serve_production.rs`,
`tests/evolve_serve_http2.rs`, `tests/orc_trap_isolation.rs`,
`tests/live_sandbox_worker.rs`, `tests/std_evolve_module.rs`, and
`tests/defense_edge_agent.rs`.

### Autonomic service daemon (`iris service-daemon`)

`iris service-daemon` runs a MAPE-K (Monitor-Analyze-Plan-Execute-Knowledge)
loop around a real HTTP service. It is a reverse proxy: clients reach the
service through `--listen`, and every request is measured on its way.

```text
iris service-daemon \
  --upstream http://127.0.0.1:8080 \
  --listen 8088 \
  --target-p99 15.0 \
  --error-budget 0.01 \
  --audit daemon-audit.json \
  --serve --port 9090
```

- **Monitor**: each interval (`--tick-ms`, default 1000) it measures p99
  latency, the error ratio, the request rate, requests in flight and cache
  hits from the traffic that passed through.
- **Analyze**: it classifies the interval -- nominal traffic, a flash crowd
  (over three times the healthy rate, with latency or load up), an upstream
  brownout (errors over `--error-budget`, or p99 over `--target-p99`), cache
  thrashing -- and computes the strain against those targets.
- **Plan**: it records the strain the active policy produced in that regime.
  When strain is above 0.15 it tries the policies it has not yet measured
  there, the regime's usual remedy first, and after that picks the one with
  the least measured strain: forward everything; shed (answer 429 once
  `--max-inflight` requests are in flight); serve the last good response to
  a `GET` from cache; throttle to the rate the service last handled while
  healthy.
- **Execute**: the proxy applies the policy from the next request on, and
  returns to forwarding after three good intervals. Each policy change is a
  new generation; every interval -- its measurements, regime, policy and
  generation -- goes into the audit ledger (`--audit`).

`--ticks N` stops after N intervals; 0 (the default) runs until stopped.
With `--serve`, `http://localhost:9090/` shows the live dashboard,
`/metrics` exports Prometheus gauges and counters (`iris_requests_total`,
`iris_p99_latency_ms`, `iris_allostatic_strain`, `iris_service_generation`,
`iris_cache_hit_ratio`, ...) and `/status` the same as JSON.

`tests/service_daemon_proxy.rs` verifies both plain-HTTP recovery and full mTLS
Keep-Alive (`--tls-cert`/`--tls-key`/`--tls-client-ca`) + chunked POST +
`https://` upstream (`--upstream-ca`) + `--cache-ttl-ms` expiration. **Limits:**
dashboard/proxy listeners speak HTTP/1.1 Keep-Alive (use `iris evolve-serve` when
HTTP/2 is required), and `iris_service_daemon` uses TLS 1.2/1.3 over TCP rather
than QUIC/HTTP/3.

## Current boundary

- Candidate validation is bounded by interpreter steps and call depth. The steps
  of one probe, scenario step or first value of the state count together over all
  its calls (since rc6; before, each call had the whole limit, so nested loops
  could go on almost without end).
- Reachable native policy/test code may not use FFI, files, network, process,
  clock, concurrency, effect-opaque closure calls, or dynamic dispatch.
- The activation gate materializes and installs native code but does not execute
  untrusted native code inside the coordinator process during validation.
- AIS/ML/tensor/NN imports compile under strict effects. Extern declarations
  require explicit contracts; bundled stdlib bodies use deterministic inferred
  transitive summaries, while user and package functions require clauses.
- The v2 program manifest supports reviewed `(str)->str` JSON (`json_v1`),
  raw/framed byte lists (`bytes_v1`), batched `f64` lists (`batch_f64_v1`),
  `()->i64` (`command_v1`), and legacy `(i64)->i64` (`scalar_i64_v1`) gateways
  with per-gateway `exclusive` or `parallel` concurrency. All gateways in a
  module switch atomically. Governed program promotion (`iris evolve --manifest`
  / `iris evolve-serve`) resolves `bring std.*` imports (while rejecting local
  file `bring` imports in in-memory candidates), judges scenarios in the
  interpreter, and hands program state (`var` at the top level or `snapshot`/
  `import` contracts) to the new generation automatically. Calls still in flight
  on the replaced generation while it is promoted can change its state after the
  snapshot; quiesce writers first when every update must carry over.
- Eight generations are retained by default. Candidate source and manifests can
  be written to the immutable content-addressed artifact store.
- Native worker framing and resource policies are connected to a validated
  Windows LPAC + Job Object launcher (`--live-sandbox` supports out-of-process
  live execution over length-framed binary stdin/stdout RPC on enforced
  platforms; Linux/macOS sandbox implementations are present in source but
  live-worker integration was verified on Windows 11 AppContainer). Workers have
  zero capabilities, opt out of broad application-package access, start
  suspended, and are resumed only after memory/CPU/process limits and bounded
  pipes are active. Unsupported platforms fail closed.
- In-process ORC execution wraps candidate invocations with `invoke_jit_trapped`
  (`iris_call_trapped`), catching both IRIS traps (`panic`, checked division/bounds)
  and OS hardware faults (Windows vectored exceptions / POSIX signals) cleanly;
  `--live-sandbox` provides separate-process memory and Job/OS resource isolation
  when strict process-level fault containment is required.
- Standalone native `std.evolve` requires the library `iris_evolve_host`: beside
  the program, beside the `iris` that started it, on the system's library path,
  or named in `IRIS_EVOLVE_LIB`. It fails closed if the library is missing or
  that variable is `none`.
- Linux/macOS live-worker sandboxing and GPU/CUDA execution are implemented in
  source; on this Windows host (no NVIDIA GPU attached), end-to-end verification
  covers CPU/ORC JIT, AppContainer `--live-sandbox`, native crypto, HTTP/1.1 +
  HTTP/2 + mTLS transport, and `service-daemon`.

These constraints are what make the current claim testable: IRIS can build and
promote bounded self-evolving software policies with measurable evidence. It is
also capable of general compiler-valid whole-program activation through the
unsafe authority below, but that mechanism makes no safety claim about candidate
behavior.

## Unrestricted whole-program authority

`UnrestrictedEvolutionAuthority` accepts any compiler-valid IRIS module whose
declared gateways match an `iris-evolution-program/2` manifest. It deliberately
does not run constitutions, canaries, effect filters, resource checks,
transaction probes, audit logging, or sandboxing. Candidate code inherits all
filesystem, network, FFI, process, hardware, and other privileges held by its
host process.

Issuing the authority requires the exact acknowledgement
`IRIS_UNRESTRICTED_SELF_MODIFICATION`. The token is non-cloneable and the unsafe
authority owns an isolated hot-swap table, so it cannot silently weaken an
existing governed coordinator. Compiler validity, manifest structure, ABI
fingerprints, ORC materialization, atomic gateway switching, generation leases,
bounded history, and exact-generation rollback remain enforced because they are
required for coherent execution, not policy controls.

Use `iris evolve-unrestricted --help` for the one-process CLI demonstration.
Long-running autonomous software embeds the Rust library API so the authority,
leases, observations, and rollback decisions remain alive with the host.
