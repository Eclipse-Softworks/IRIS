# Evolution demo

A cart that keeps moving while its controller is replaced, to show IRIS
evolving code in real time.

The pieces:

- [plant.iris](plant.iris) — the cart: 1.2 kg with viscous drag, pushed by a
  motor force.
- [baseline.iris](baseline.iris) — generation 1: the sloppy proportional
  controller `0.5 * error`.
- [candidates/pd_law.iris](candidates/pd_law.iris) — generation 2: the improved
  PD law, saturated at the actuator rating.
- [cases.json](cases.json) — canary cases the candidate is scored against.
- [constitution.txt](constitution.txt) — the trusted rule, pinned by SHA-256:
  the commanded force must be finite and within +/-10 N.

`iris evolve-live` runs the loop: it leases the active generation of
`policy(error, velocity) -> f64` every control period, and between steps offers
the candidate to the evolution coordinator. The candidate passes the seven
gates (tests, rollback probe, canary against the optimal law, constitution,
allocation-free proof, ORC activation), drives a copy of the cart better than the
baseline in 16 fresh random trials, and is hot-swapped in — every event is
printed as it happens.

## Run

```powershell
powershell -ExecutionPolicy Bypass -File projects/evolution_demo/run.ps1
```

Expect to see the story in real time:

```text
[t=   0.00s] installed       generation 1: baseline controller
[t=   4.00s] offered         pd_law: ... bytes of IRIS
[t=   4.00s] promoted        pd_law: generation 2 after 7/7 gates (canary error ... -> 0); 16 fresh trials: ... better in 16, worse in 0
```

The cart keeps moving the whole time: generation 2 is leased from step
~t = 4.00 s onward, while the first setpoint is being driven.
