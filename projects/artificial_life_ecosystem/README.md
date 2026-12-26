# Meadow Ecosystem

A meadow of grass patches, grazers that eat the grass, and hunters that eat
the grazers. Every creature carries two genes, its top speed and how far it
senses, and passes them on with small random changes, so the populations
evolve under whatever the meadow rewards. The console is built with
`std.ui_studio`.

The meadow is 100 m by 70 m, wraps at its edges, and is cut into 70 patches
of 10 m. Each tick:
1. Every grazer flees the nearest hunter it senses; otherwise, if its patch is poor, it heads for the richest patch it can see; otherwise it stays. Then it eats from the patch it is on.
2. Every hunter that is neither resting nor fed (energy 40 or more) chases the nearest grazer it senses. When it gets within 1 m it lunges once: it catches the grazer with probability `hunter speed / (hunter speed + grazer speed)`, and after a miss it rests for 16 ticks.
3. Everyone pays energy for living: a fixed cost, a cost that grows with the square of the speed moved, and a cost for each metre of sensing.
4. Creatures that starved, were eaten or reached their lifespan die. A creature with enough energy splits in two, and the child's genes are its parent's, each changed by a random amount with a standard deviation of 5%. A split is refused while the species is at its limit (220 grazers, 24 hunters).
5. Grass regrows by 2% of what is missing on each patch.

Fast or far-sighted creatures pay more to live, so a gene spreads only where
the meadow rewards it more than it costs. This is a model built to show
selection at work, not a model of any real species: the costs and limits were
chosen so that both species persist in most worlds (12 of 16 in the runs
below; see "Tuning").

## Files

| File | What it holds |
|---|---|
| `world.iris` | The meadow and its rules: `Species`, the inherited `Genome` and the fixed `Body` of each species (both `copy record`s), `Creature`, how a creature died (`Death`: `Starved`, `Eaten(hunter id)`, `OldAge`), why a split was refused (`BirthRefused.Crowded(limit)`), `Settings`, a seeded `Rng`, the spatial index, `world_step`, `split`, and the per-tick `Census` |
| `selftest.iris` | Asserted checks of the geometry, energy, hunting, genomes, births, deaths and short runs |
| `evolve.iris` | Sixteen seeds with and without hunters, asserted (see below) |
| `view.iris` | Application state (`App`, with a `Page` choice), the four scenarios, the `std.ui_studio` view, the meadow canvas, and event handling |
| `main.iris` | The window's frame loop, command-line flags, and the `test_` functions |

How the types are used:
- A death is a `Death`, so the code that counts deaths must handle each cause; the Genes page charts them by cause, and `Eaten` carries the hunter that made the catch.
- `split` returns `result<(Creature, Creature, Rng), BirthRefused>`: the step cannot add a child without handling a refused split, which it counts.
- `Genome`, `Body`, `Settings` and `Rng` are `copy record`s: small values passed and returned freely, never shared. The random generator is threaded through every step, so a seed always gives the same world, on both backends.

## Run it

From this directory:

```bash
iris run selftest.iris                 # asserted checks
iris run evolve.iris                   # 16 seeds x 2, asserted (about a minute natively)
iris test main.iris                    # app tests (native)
iris run main.iris                     # open the console
iris run main.iris -- --headless-snapshot shot.png --ticks 1500 --page populations
```

The command-line flags are:
- `--scenario` is 0 to 3, in the order of the sidebar.
- `--seed` is 1 to 99.
- `--ticks` runs that many ticks before the snapshot, up to 3000.
- `--no-hunters` starts without hunters.
- `--page` is `meadow`, `populations` or `genes`.
- `--light` selects the daylight theme.

The console has:
- Run/Pause, 1 tick, 100 ticks and Reset buttons; a **Hunters** toggle and a **Seed** stepper, each of which starts a new world; and a stepper for ticks per frame.
- In the sidebar: the four scenarios ("Hunters and grazers", "Grazers alone", "Lean meadow" with half the regrowth, "Fast mutation" with three times the mutation); the living populations and their mean genes; deaths by cause, births and refused splits since tick 0; and the world's settings.
- A **Meadow** page: stat cards, the meadow from above (patches shaded by grass, grazers as small discs, hunters as larger discs with a line showing where they head, hollow while resting), and run progress.
- A **Populations** page: six charts over time: both populations, total grass, the hunters' mean speed, and the grazers' mean sensing range and speed.
- A **Genes** page: the grazers' sensing ranges and the hunters' speeds as histograms, grazer deaths by cause, and a paged table of every living creature, oldest first.

## What has been checked (Windows, debug build)

The sixteen-seed runs and the three mutants under "Tuning" were measured on
2026-12-25, the rest on 2026-12-23 unless it says otherwise.

- **`evolve.iris` passes natively (with `IRIS_LEAK_CHECK=1`); it was not run on the interpreter.** It runs sixteen seeds for 2000 ticks each, with hunters and without. The constants in `world.iris` were tuned on seeds 1 to 8. Seeds 9 to 16 were run only after tuning, to see whether the results hold on worlds the tuning never saw. Hunters start with speed 1.0 and grazers with sense 6.0 m and speed 0.55.

  Seeds 1 to 8 (tuned on):

  | Seed | With hunters, at tick 2000 | Hunter speed | Grazer sense (m), with / without hunters | Grazer speed, with / without | Ticks hunters spent at their limit |
  |---|---|---|---|---|---|
  | 1 | 50 grazers, 24 hunters | 1.39 | 7.39 / 5.69 | 0.58 / 0.59 | 82% |
  | 2 | **both gone** (grazers eaten out) | – | – / 6.75 | – / 0.58 | 75% |
  | 3 | 56 grazers, 24 hunters | 1.27 | 7.34 / 5.98 | 0.62 / 0.59 | 71% |
  | 4 | 102 grazers, 24 hunters | 1.37 | 5.71 / 6.52 | 0.54 / 0.53 | 87% |
  | 5 | 44 grazers, 11 hunters | 1.46 | 7.69 / 5.78 | 0.66 / 0.57 | 75% |
  | 6 | 79 grazers, 24 hunters | 1.12 | 6.94 / 5.90 | 0.61 / 0.53 | 57% |
  | 7 | 94 grazers, 24 hunters | 1.43 | 6.02 / 5.86 | 0.70 / 0.58 | 88% |
  | 8 | 113 grazers, 11 hunters | 1.48 | 7.70 / 5.31 | 0.72 / 0.63 | 42% |

  Seeds 9 to 16 (not tuned on):

  | Seed | With hunters, at tick 2000 | Hunter speed | Grazer sense (m), with / without hunters | Grazer speed, with / without | Ticks hunters spent at their limit |
  |---|---|---|---|---|---|
  | 9 | 153 grazers, **hunters gone** | – | – / 5.77 | – / 0.54 | 59% |
  | 10 | 55 grazers, 19 hunters | 1.44 | 8.27 / 5.45 | 0.60 / 0.52 | 44% |
  | 11 | 58 grazers, 23 hunters | 1.42 | 4.91 / 6.46 | 0.71 / 0.55 | 89% |
  | 12 | 148 grazers, **hunters gone** | – | – / 5.61 | – / 0.54 | 60% |
  | 13 | 54 grazers, 24 hunters | 1.38 | 7.56 / 5.87 | 0.55 / 0.48 | 79% |
  | 14 | 85 grazers, 24 hunters | 1.37 | 6.47 / 5.62 | 0.62 / 0.53 | 62% |
  | 15 | 91 grazers, 24 hunters | 1.31 | 6.21 / 5.37 | 0.60 / 0.61 | 80% |
  | 16 | 162 grazers, **hunters gone** | – | – / 5.47 | – / 0.62 | 33% |

  What this shows, and its limits:
  - **Hunters got faster wherever they survived:** from 1.0 to between 1.12 and 1.48, in all 12 worlds that kept both species.
  - **Grazers usually, but not always, sensed further with hunters around:** in 6 of the 7 surviving worlds among the tuning seeds and 4 of the 5 among the fresh ones. The exceptions are seeds 4 and 11.
  - **Grazers were faster with hunters in 10 of the 12 worlds:** 6 of 7 on the tuning seeds and 4 of 5 on the fresh ones. In the exceptions, seeds 1 and 15, they were slower by less than 0.005 m per tick.
  - **4 of the 16 worlds lost a species within 2000 ticks.** In seed 2 the hunters ate every grazer and then starved. In seeds 9, 12 and 16 the hunters died out and the grazers lived on.
  - **The hunter limit does much of the work.** In the worlds that kept both species, the hunters spent between 42% and 89% of the ticks at their limit of 24, so for much of each run the limit, not the grazers, set how many hunters there were.
  - **What happens in one seed means little.** The worlds are chaotic. When the last digits of `std.math`'s `atan2` changed on 2026-12-25, every world with hunters took another course: seed 4, whose grazers had been eaten out, kept both species, and seed 2 lost them. The totals moved less: 13 worlds had kept both species before, 12 did after.
  - These are sixteen seeds, one set of constants and 2000 ticks, with no statistical test. The counts are asserted so that a change to the rules shows up, not because they are significant.

- **`selftest.iris` passes natively (with `IRIS_LEAK_CHECK=1`) and on the interpreter, with identical output.** It checks against values worked by hand from the constants:
  - wrapping distances and patch numbers, and the catch probability;
  - one grazer's energy after a tick of eating (+0.49) and the grass it leaves; starvation; old age;
  - hunting: a catch gives the hunter 30 energy less its costs; a miss makes it rest for 16 ticks; over 40 seeded lunges at equal speeds between 18 and 34 succeed; a fed hunter does not hunt;
  - mutation stays within the gene limits and repeats for a repeated seed; a split's energies, generation and id; a refused split at the limit;
  - whole runs: the same seed gives the same world; every creature is accounted for (90 + births − deaths = living); populations stay within their limits; the census has one entry per tick.
- **The four app tests pass natively (`iris test main.iris`, with `IRIS_LEAK_CHECK=1`) and on the interpreter.** `iris test` runs natively only, so the interpreter run called them from a temporary `main`. They cover the layout of all three pages; every control, driven by simulated pointer events; a whole 3000-tick run from the toolbar; and painted frames on the headless host, where the meadow canvas must draw exactly one shape per patch, one per grazer and two per hunter.
- **Mutants.** Each of these makes a check fail: hunters that never stop hunting, no hunter limit, and lunges that never miss each fail `evolve.iris`; ignoring the Hunters toggle fails the controls test; drawing hunters without their heading line fails the painted-frames test.
- **Snapshots.** A headless snapshot of the Meadow page at tick 300 is byte-identical from the native build and the interpreter. The interactive window was not opened in this check; the headless host draws the same frames.

Not checked: the desktop window under real input, any display scaling but 100%, and any platform but Windows.

## Tuning

The constants were tuned by trying values over seeds 1 to 8 until both
species persisted in most of those worlds. Three rules hold the system
together; each was measured by removing it and rerunning seeds 1 to 8 (the
three mutants above):
- **Hunters stop hunting when fed** (energy 40). Without this rule, both species lasted 2000 ticks in only 2 of the 8 worlds. In 5 the hunters died out and the grazers lived on; in 1 the hunters ate every grazer and starved.
- **Hunters are limited to 24.** Without the limit, both species lasted in 1 of the 8 worlds. The hunters died out in the other 7, and in one of them they had eaten every grazer first.
- **A lunge can miss**, and the faster creature is likelier to win. With every lunge succeeding, all 8 worlds kept both species, but the hunters' speed rose far less: it ended between 0.99 and 1.25, against 1.12 to 1.48 with the rule. Grazers sensed further than without hunters in 5 of the 8. Most of the rise in hunter speed reported above depends on this rule.
