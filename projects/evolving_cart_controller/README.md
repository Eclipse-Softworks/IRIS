# Evolving cart controller

A cart that keeps moving while its controller is replaced. The plant, every
controller and the reference derivation are IRIS; `iris evolve-live` runs
the loop:

1. every 20 ms it leases the active generation of
   `policy(error, velocity) -> f64`, asks it for a force, and steps the plant
   (`plant.iris`, served natively through the record ABI);
2. between steps it offers candidate controllers to the evolution
   coordinator: hand-written ones on a schedule, and, with `--search`, the
   winner of a float search running beside the loop. A candidate is
   hot-swapped in only after all seven gates (tests, rollback probe, canary
   against the optimal law, constitution, allocation-free proof, ORC
   activation). As part of the canary it also drives a copy of the cart in 16
   fresh trials, from random places to random targets, and must get there better
   than the running controller;
3. after a swap the replaced controller goes on driving such a copy. When the
   real cart falls clearly behind it, the swap is undone. A force outside the
   motor's ±10 N rating undoes it in that same step, and the step is recomputed
   with the restored generation;
4. every decision is appended to a hash-chained audit log.

| File | Role |
| --- | --- |
| [plant.iris](plant.iris) | 1.2 kg cart with viscous drag |
| [reference.iris](reference.iris) | Derives the LQR-optimal gains from the plant (discrete Riccati), checks the saturated loop settles, writes `cases.json` |
| [baseline.iris](baseline.iris) | Generation 1: `0.5 * error` |
| [candidates/pd_with_history.iris](candidates/pd_with_history.iris) | Allocates: refused by the allocation-free proof |
| [candidates/lqr_with_gap.iris](candidates/lqr_with_gap.iris) | Optimal, but at rest 4 m from the target it stops: promoted, then undone |
| [candidates/lqr_unclamped.iris](candidates/lqr_unclamped.iris) | Optimal near the operating point, unsaturated: refused in a fresh trial |
| [candidates/lqr_saturated.iris](candidates/lqr_saturated.iris) | Optimal and saturated: stays |
| [constitution.txt](constitution.txt) | The trusted rule, pinned by SHA-256 |

## Run

```powershell
$p = "projects/evolving_cart_controller"
$h = (Get-FileHash $p/constitution.txt -Algorithm SHA256).Hash.ToLower()
iris evolve-live --plant $p/plant.iris --baseline $p/baseline.iris `
  --candidate $p/candidates/lqr_with_gap.iris `
  --candidate $p/candidates/pd_with_history.iris `
  --candidate $p/candidates/lqr_unclamped.iris `
  --candidate $p/candidates/lqr_saturated.iris `
  --cases $p/cases.json --constitution $p/constitution.txt --constitution-sha256 $h `
  --audit target/cart/audit.jsonl --audit-head target/cart/audit.head.json `
  --min-output=-10 --max-output 10 --setpoints 1,5,-2,3 --hold 8 --offer-every 4 `
  --require-allocation-free --trial-seed 1
```

`--trial-seed 1` repeats the trials below. Leave it out, and each candidate gets
secret tasks of its own; in about 1 of 17 runs they show the gap of
`lqr_with_gap`, which is then refused at once. Add `--search --seed 7` to let a float search propose its own law, and
`--realtime` to pace the loop to the wall clock (32 s). Regenerate the cases
with `IRIS_WRITE_CASES=projects/evolving_cart_controller/cases.json iris run
projects/evolving_cart_controller/reference.iris`.

## Fit and validate on separate cases

With a rebuilt compiler, the following command uses only `cases.json` to fit an expression. The promotion checks reserve `held_out.json` for evaluation. The 12 labels come from the same reference law clipped to ±10 N at new inputs, including large errors in both directions.

```powershell
$p = "projects/evolving_cart_controller"
$h = (Get-FileHash $p/constitution.txt -Algorithm SHA256).Hash.ToLower()
$d = New-Item -ItemType Directory -Path "target/cart-$([guid]::NewGuid())"
.\target\debug\iris.exe evolve-live --plant $p/plant.iris --baseline $p/baseline.iris `
  --search --seed 7 --training-cases $p/cases.json --cases $p/held_out.json `
  --constitution $p/constitution.txt --constitution-sha256 $h `
  --audit "$d/audit.jsonl" --audit-head "$d/head.json" `
  --min-output=-10 --max-output 10 --setpoints 1,5,-2,3 --hold 8 --offer-every 4 `
  --require-allocation-free
```

The search proposes the raw expression and a variant with the output range applied. Both are generated before the coordinator sees either candidate. Each faces the normal checks against the then-active controller. Allow time for two offers. Empty inputs, duplicates within or across the two files, non-finite values and incorrect input counts are rejected. Without `--training-cases`, the legacy search still fits and evaluates on the same cases. The independent split checks only these sample inputs and does not prove generalization.

## What was observed (2026-12-29, Windows)

```text
[t=   0.00s] installed       generation 1: baseline controller; 16 fresh trials for each candidate, result watched after a swap
[t=   4.00s] promoted        lqr_with_gap: generation 2 after 7/7 gates (canary error 52066538418 -> 0); 16 fresh trials: cost 3.569132 vs 13.173742, better in 16, worse in 0
[t=   8.00s] rejected        pd_with_history: evolution gate 'resource_and_abi' failed: allocation-free proof failed ...
[t=  10.70s] rolled back     generation 2: the result got worse: 3.999 from the target, where the controller before would be 0.332 from it; generation 1 restored
[t=  12.00s] rejected        lqr_unclamped: evolution gate 'shadow_canary' failed: the trusted constitution rejected an answer in fresh trial 1 of 16
[t=  16.00s] promoted        lqr_saturated: generation 3 after 7/7 gates (canary error 52066538418 -> 0); 16 fresh trials: cost 3.569132 vs 13.173742, better in 16, worse in 0

setpoint  final error  settled        peak force  generation
   1.000      +0.0010  after 6.04 s        2.144  2
   5.000      -1.7007  no                  1.999  1
  -2.000      -0.0000  after 3.32 s       10.000  3
   3.000      +0.0000  after 2.98 s       10.000  3
```

With `--search --seed 7` the search recovers the LQR law from the 25 canary
cases, `4.34017662287 * x0 - 3.46534329407 * x1` (reference.iris:
4.340176623413, 3.465343295175). The trials refuse it, because far from the
target it asks for more than the rating; the same law kept within the rating
passes. `tests/evolve_live_cli.rs` checks these runs.

Limits: one plant contract (position, velocity, force, dt); the constitution
is an output range; the given cases measure closeness to a reference
law; the fresh trials measure the mean distance from the target, and nothing else.
