# Autonomous Organism

A simulated organism has to keep three vital signs in range: energy, core
temperature and integrity. Every hour it takes one of five actions. The
climate changes from era to era without warning, and with it what each
action does: foraging finds less food in a freeze, and exposure wears the
body down in a storm. Three controllers are compared:

- **the learner**, the `std.ais` autopilot. It learns a model of what its
  actions do as it lives, and each hour picks the action the model predicts
  will keep the vital signs most viable;
- **the frozen autopilot**, the same autopilot, which stops learning when
  the first era ends;
- **the reflex rules**, five fixed rules written for this body.

The desktop window, built from `std.ui_studio` widgets, shows the organism
in its world, its vital signs, what its model believes, and trials that
compare the controllers.

**Everything here is simulated, and simple.** The body is a few lines of
arithmetic (`body_step` in `body.iris`), and the controllers see its vital
signs exactly. Within an era the body's response is close to linear in its
state and action, which is the form of the autopilot's model. That suits
the learner. The parts the model cannot represent exactly are the clamps at
0 and 100, the thermal damage outside 35 to 39 °C, and shelter's slower
heat exchange.

## Running it

```bash
iris run main.iris                  # the window
iris test main.iris                 # 6 app tests
iris run selftest.iris              # asserted checks of the model
iris run trials.iris                # 220 lives; asserts the results below
iris run main.iris -- --headless-snapshot shot.png --hours 520
```

The snapshot flags are `--seed N`, `--hours H`, `--frozen` or `--reflex`,
`--no-safety-rules`, `--trials N`, `--trial-first F`,
`--page organism|vitals|learning|trials` and `--light`.

## The window

- **Organism:** a strip along the top shows the life's eras, past and to
  come, with a cursor at the present hour. Below it, the present era's sky,
  weather and temperature this hour, and the organism. Its size shows its
  energy, its colour its core temperature (blue when cold, green at 37 °C,
  red when hot), and the ring around it its integrity. A dome covers it
  while it shelters. Cards give the climate and the three vital signs
  against their preferred ranges.
- **Vitals:** energy, core temperature, integrity and the climate's
  temperature, by hour.
- **Learning:** how wrong the model was about each hour, and the risk it
  predicted for the actions it took. Both are 24-hour means, starting after
  the first day, because the newborn model's first guesses dwarf everything
  after them. A table sets what the model believes each action would do in
  the next hour beside what it would really do. The reflex rules use no
  model, so this page has nothing to show for them.
- **Trials:** lives each world from a first seed (1 to 40 seeds) with every
  controller. It charts how many were alive at hour 2000, the mean hours
  lived and the share of comfortable hours, and lists every life.
- **Sidebar and toolbar:** the controller; the switch for the safety rules;
  how this life is going and the log; **Live**/**Pause**, **1 hour**,
  **1 day** and **Reset**; the world seed; and the frames per hour.
  Changing the controller, the safety switch or the seed starts a new life,
  and the safety switch also clears the trials. The window opens on
  seed 21, the first of the seeds that were not used for tuning.

## The model

| Part | What it does |
|---|---|
| Life | Up to 2000 hours. The organism is born with energy 80, core temperature 37 °C and integrity 100. |
| Eras | The first 150 hours are temperate. Then each era lasts 100 to 249 hours and is never the same as the one before; the seed decides. Each hour the temperature wobbles by up to 2 °C either way about the era's mean. |
| Climates | Temperate: 22 °C, food 4.8 an hour of foraging, hazard 0.1 an exposed hour. Heatwave: 40 °C, food 2.4, hazard 0.1. Freeze: 2 °C, food 2.6, hazard 0.1. Storm: 18 °C, food 2.4, hazard 1.6. |
| Temperature | Each hour the core moves 6% of the way towards the climate's temperature plus 15 °C (3% when sheltered). Cooling takes 1.5 °C off, warming adds 1.5 °C, and foraging adds 0.3 °C. At 44 °C the organism overheats and at 30 °C it freezes. |
| Energy | Each hour costs 0.3, plus 0.5 for foraging or warming, 0.4 for cooling and 0.1 for sheltering. Foraging adds the climate's food. Energy stays between 0 and 100. |
| Integrity | Each hour it loses the hazard (an eighth of it when sheltered), 1 for each °C outside 35 to 39 °C, and 3 when starving. With energy above 30 it repairs: 1 when resting, 0.6 when sheltering and 0.3 otherwise. At 0 the organism is worn out. |
| Learner | `autopilot_new` from `std.ais`. Its world model is linear in the vital signs and in one input for each action other than resting, and is fitted by recursive least squares, forgetting 5% an hour (forgetting 0.95). Each hour it chooses the action with the least predicted risk one hour ahead. The risk comes from viability bounds: energy preferred 50 or more (weight 6), core temperature 36 to 38 °C, and integrity 80 or more. A small bonus goes to actions the model is unsure of. |
| Safety rules | Four rules bind both autopilots: never warm above 38 °C, never cool below 36 °C, cool above 40.5 °C, and warm below 33.5 °C. They can be switched off. |
| Reflex rules | Cool above 38 °C, warm below 36 °C, shelter when the last hour cost more than 0.25 integrity, forage when energy is under 60, and otherwise rest. |

## Results

These were measured with `trials.iris` on 2026-12-23. It asserts every
number quoted here, so a change that moves one makes it fail. A comfortable
hour has energy of 50 or more, a core temperature of 36 to 38 °C and
integrity of 80 or more.

**How it was tuned.** The climates, the reflex rules' thresholds, the
autopilot's horizon and energy weight, and the safety rules were all set by
watching lives on seeds 1 to 20. Tuning changed:

- the climates, several times, until the world could be survived;
- the reflex thresholds, from 38.5 °C, 35.5 °C and 1.0 integrity to 38 °C,
  36 °C and 0.25;
- the horizon, from 5 hours to 1: the autopilot holds one action over its
  horizon, and over 5 hours no single action kept every vital sign viable,
  so it stopped foraging in a heatwave;
- the energy weight, from 1 to 6;
- the safety rules, which were added after the learner warmed itself at
  43 °C.

Seeds 21 to 40 were first run after tuning had ended, and nothing was
changed after that.

| Seeds | Controller | Alive at hour 2000 | Mean hours lived | Comfortable | Safety overrides | Deaths, by era |
|---|---|---|---|---|---|---|
| 21–40 (fresh) | Learner | 20 of 20 | 2000 | 45.3% | 43 | none |
| | Reflex rules | 18 of 20 | 1927 | 42.3% | – | storm 2 |
| | Frozen after era 1 | 2 of 20 | 872 | 45.9% | 1 | heatwave 4, storm 14 |
| 1–20 (tuned on) | Learner | 20 of 20 | 2000 | 39.9% | 39 | none |
| | Reflex rules | 17 of 20 | 1855 | 38.7% | – | storm 3 |
| | Frozen after era 1 | 4 of 20 | 922 | 45.5% | 3 | temperate 1, heatwave 2, storm 13 |

The learner on the fresh seeds, with one setting changed at a time:

| Change | Alive at hour 2000 | Mean hours lived | Deaths, by era |
|---|---|---|---|
| None (forgetting 0.95, safety rules on) | 20 of 20 | 2000 | none |
| Forgetting 1.0 (never forgets) | 19 of 20 | 1937 | storm 1 |
| Forgetting 0.99 | 20 of 20 | 2000 | none |
| Forgetting 0.9 | 18 of 20 | 1933 | freeze 1, storm 1 |
| No safety rules | 18 of 20 | 1910 | heatwave 1, freeze 1 |
| No safety rules, seeds 1–20 | 14 of 20 | 1750 | heatwave 1, freeze 5 |

The checks in `selftest.iris` and `trials.iris` contain the asserts behind
every claim below. **Verified** means it ran this session on both backends,
with the same output on each.

- **On worlds it was not tuned on, the learner kept all 20 organisms alive,
  the reflex rules 18 and the frozen autopilot 2** (Verified). *Limit:*
  that is 20 worlds of one simulated body, and the reflex rules were
  written and tuned along with everything else. Better reflex rules may
  exist, and a body whose response is far from linear would suit the
  learner's model less.
- **Learning as it lives is what keeps the autopilot alive** (Verified).
  The frozen autopilot keeps the model it learned in the temperate first
  era, and 18 of its 20 lives on the fresh seeds ended in storms and
  heatwaves. On seed 21, late in the heatwave, its predictions of the next
  hour were off by 0.73 on average (the mean absolute error over the three
  vital signs); the learner's by 0.05. *Limit:* any
  controller that keeps learning would beat one that stops. This shows that
  learning matters here, not that this way of learning is a good one.
- **The model is surprised by each new era, and then learns it** (Verified
  on seed 21; the Learning page shows it for any seed). In the first 30
  hours of seed 21's first storm, the learner's predictions were off by
  0.45 on average; for the rest of the storm, by 0.06. *Limit:* this body
  is close to linear, so a linear model can learn it quickly.
- **The safety rules carry part of the result** (Verified). Without them,
  the learner kept 18 of 20 alive on the fresh seeds, no better than the
  reflex rules, and 14 of 20 on the seeds it was tuned on. With them, they
  overruled it 43 times in its 20 fresh lives. *Limit:* the rules are
  knowledge about this body written by hand. The learner does not work out
  everything for itself.
- **Forgetting helps a little** (Verified). A model that never forgets kept
  19 of 20 alive; forgetting 0.99 or 0.95 kept 20; forgetting 0.9 kept 18.
  *Limit:* one life each on 20 worlds is too few to rank 0.99 against 0.95.
  0.95 was chosen before these runs and was not changed after them.
- **The frozen autopilot's high comfort share is not a good sign.** Comfort
  is a share of the hours lived, and most of its hours were in the
  temperate era it had learned.

## Verification

| Check | Result |
|---|---|
| `selftest.iris` | Passes natively, with no leaks under `IRIS_LEAK_CHECK=1` (about 3 s), and on the interpreter (`IRIS_FORCE_INTERP=1`, 33 s, 47 MB), with identical output. It checks the body's arithmetic case by case, the eras of 40 seeds, death, the reflex rules, the safety rules, and whole lives: what the learner's model learns, when the frozen one stops, and its error before and after a change of era. |
| `trials.iris` | Passes natively, with no leaks (about 5.5 s), and on the interpreter (21 minutes, 44 MB). It asserts every number in the results tables, and the output the interpreter run kept matched the native output line for line. |
| App tests (`iris test main.iris`) | 6 of 6 pass natively, with no leaks, and 6 of 6 on the interpreter (54 s, peak 1.4 GB). The tests lay out the four pages; drive every control by clicking it; live seed 21 to the end from the toolbar with the learner (alive at hour 2000) and with the frozen autopilot (worn out at hour 590, in a storm); check the learner's model against the truth after 400 hours; run a trial and check it against the same life lived on the Organism page; and count the canvas's draw commands in four eras. |
| Snapshot | Two frames, the Organism page at hour 520 (`--hours 520`) and the Learning page at hour 900 (`--hours 900 --page learning`), are each byte-identical when drawn natively, by `iris run` and on the interpreter. |
| Mutants | Each change below was made to a copy of the project, and each was caught by the check named. Without the safety rules, `selftest.iris` and `trials.iris` fail. With forgetting 1.0, `trials.iris` fails. If the frozen autopilot keeps learning, `selftest.iris` and `trials.iris` fail. If shelter gives no cover, `selftest.iris` fails. If the model's error is not recorded, `selftest.iris` fails. If the app ignores the controller buttons, the controls test fails. Without the legend, the frames test fails. |

## IRIS in this project

- **Choice types with payloads**: `Death` (`Overheated(hour)`,
  `Froze(hour)`, `WornOut(hour)`), and `Action`, `Era`, `Controller` and
  `Page`. Every one is taken apart with an exhaustive `when`, and a life's
  end is an `option<Death>`.
- **Value records**: `copy record Body`, `Climate` and `Rng`. `body_step`
  is a pure function of the body, the climate and the action. The random
  number generator is passed along, so every life is reproducible from its
  seed.
- **Records with defaults**: `Setup { forgetting: 0.95, safety_rules: true }`
  is the tuned autopilot, and each trial changes one field
  (`Setup { safety_rules: false }`).
- **Ownership**: a life is passed by value and returned updated
  (`life_step(l: Life) -> Life`), and read through borrows (`&Life`). The
  move checker rejects any use of a life after it has been moved.
- **`std.ais`**: `autopilot_new`, `autopilot_step` and
  `autopilot_with_learning`; `viability_bound_new`; `safety_policy_new`,
  `safety_forbid_when` and `safety_require_when`; and `wm_predict` for the
  Learning page.
- **`std.ui_studio`**: stat cards, line and bar charts, data grids, tabs,
  nav items, a toggle, steppers, a split pane, a modal, banners and toasts.
  The world is drawn with `draw_cmd_*` calls (gradients, arcs, lines and
  text) over the `world` card.

## Files

| File | Contents |
|---|---|
| `body.iris` | The world, the body, the controllers and a life. |
| `selftest.iris` | Asserted checks of each part, with the arithmetic in comments. |
| `trials.iris` | The trials behind the results tables. |
| `view.iris` | The window's state, widgets, world canvas and event handling. |
| `main.iris` | The frame loop, the snapshot flags, and 6 app tests. |
