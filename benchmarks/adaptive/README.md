# Adaptive benchmarks

Three small experiments on programs that change themselves while they run. Each one compares a program that adapts with
one that does not, under the same conditions and with the same number of tries. All of them are simulations: they show
what the methods do, not how a real motor, planet or server behaves.

Every number below was printed by an IRIS program in this folder. `runner.py` runs the programs and writes the tables; it
holds no results of its own.

## Results

<!-- results -->

Measured on 2026-12-26 with IRIS 1.1.0-rc6 (AMD Ryzen 7 5800HS with Radeon Graphics, Windows 11).

**1. Damaged plant**: how often the weight stayed up.

| What the motor does | Fixed controller | Adapting controller | Fault noticed after (median) | Largest angle when adapting |
| --- | ---: | ---: | ---: | ---: |
| Pulls the wrong way | 0 of 500 | 500 of 500 | 40 ms | 0.081 rad |
| Wrong way at half strength | 0 of 500 | 500 of 500 | 40 ms | 0.074 rad |
| Right way at 30% strength | 500 of 500 | 500 of 500 | 40 ms | 0.058 rad |
| Stays healthy | 500 of 500 | 500 of 500 | - | 0.045 rad |

The repaired policy also passed 7 of 7 gates of `iris evolve`: `language_safety`, `resource_and_abi`, `deterministic_tests`, `transaction_rollback`, `safety_constitution`, `shadow_canary`, `verified_activation`.

**2. Conserved quantities**: runs that found a formula which also stays constant on orbits the search never saw.

| System | Search | Found | Formulas tried (median) | First formula found |
| --- | ---: | ---: | ---: | ---: |
| Weight on a spring | archive | 10 of 10 | 8,331 | `((v * v) + (4 * (x * x)))` |
| Weight on a spring | plain luck | 0 of 10 | - | - |
| Planet around a star | archive | 7 of 10 | 4,518 | `(((x * vy) + vx) - ((vx * y) + vx))` |
| Planet around a star | plain luck | 7 of 10 | 12,080 | `(((y * vx) - (vy * x)) - ((x - x) * (x - vx)))` |

**3. Changing conditions**: windows needed to settle on a good batch size.

| Server | New condition (median) | Condition returns (median) | Visits that never got good | Points, of the best possible |
| --- | ---: | ---: | ---: | ---: |
| Never changes | never | never | 360 of 360 | 60.5% |
| Learns, no memory | 24 | 24 | 137 of 360 | 71.0% |
| Learns and remembers | 24 | 12 | 65 of 360 | 88.6% |

<!-- end of results -->

## What the experiments do

### 1. Damaged plant

[`plant.iris`](01_damaged_plant/plant.iris) holds a falling weight upright with a motor. At a random moment the motor
starts to pull the wrong way or loses strength, and the weight gets a push. The program is not told. It compares what
each command should have done with what it did. After three wrong answers in a row it measures the motor from its last
commands and carries on with the measured value.

- 500 trials for each case, with random starts, pushes and moments of failure. The fixed controller plays the same ones.
- The healthy case checks for false alarms.
- The weight, motor and sensor noise are simulated, and the program knows how strongly the weight tends to fall.

The gates are a separate check. A small policy written by hand (`candidate.iris`) replaces another (`baseline.iris`) through
`iris evolve`, and the runner reads from the audit log which gates it passed. The simulation does not load it.

### 2. Conserved quantities

[`discover.iris`](02_symbolic_discovery/discover.iris) gets measured points of four orbits, with noise, and looks for a
formula whose value stays the same along each orbit but differs between orbits. It builds formulas from the measured
variables, the numbers 1, 2 and 4, and `+ - *`. A formula counts as found if it drifts by less than 0.1% on three other
orbits.

- The search is never given the known law, and no first candidate is written by hand.
- Plain luck gets the same number of formulas, 20,000 a run, as the archive search.
- There are ten runs of each. A difference of one or two runs means nothing.
- The set of numbers and operators is small and contains what these two laws need. Laws that need a division or a root,
  such as the energy of the planet, cannot be found.

### 3. Changing conditions

[`queue.iris`](03_nonstationary_generalization/queue.iris) simulates a server that works on requests in batches. Three
conditions take turns, three times each, and each needs another batch size. The program sees only the score of the size it
just used. Two learners search in the same way when the score falls, and one of them first tries the sizes that worked
before.

- 40 runs with random arrivals. One window is 2,000 ticks, and a condition lasts 60 windows.
- "Good" means at least 92% of the best score possible under that condition.
- The learner is simple and often gets stuck on a size that is not good enough, as the table shows.

## Running them

```sh
cargo build --release
python benchmarks/adaptive/runner.py
```

`--iris PATH` picks another compiler, and `--dry-run` prints the results without changing any file. The programs also run
on their own, for example `iris run benchmarks/adaptive/01_damaged_plant/plant.iris`. They were run as native programs
only; the interpreter's step limit is too low for them.

`cargo test --test adaptive_benchmarks` checks the gates and the archive in the compiler itself.

## Earlier results

Until December 2026 this page reported numbers that the programs had not measured: the learner in the third experiment
never learned, the search in the second one started from the known law, and several figures were constants in the
scripts. Please do not quote them.
