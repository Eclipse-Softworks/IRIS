# Search and Rescue Drone

A simulated drone searches for a missing hiker. It keeps a probability map of
where the hiker may be and updates it after every look with its camera
(Bayesian search). A planner chooses where to fly next. A supervisor can
refuse the planner's step, to keep the drone out of a no-fly zone and to
bring it home before its battery runs out. The desktop console, built from
`std.ui_studio` widgets, shows the map, the search's progress, and trials
that compare the planners.

**Everything here is simulated.** The hiker stays in one place. The camera
never reports a hiker who is not there. The drone always knows exactly where
it is, there is no wind, and flight time depends only on distance. None of
this has flown on a real drone.

## Running it

```bash
iris run main.iris                  # the console
iris test main.iris                 # 5 app tests
iris run selftest.iris              # asserted checks of the model
iris run compare.iris               # 560 searches; asserts the results below
iris run main.iris -- --headless-snapshot shot.png --seed 4 --ticks 90 --show-hiker
```

The snapshot flags are `--scenario 0..3`, `--seed N`, `--ticks T`,
`--lawnmower`, `--unsupervised`, `--show-hiker`, `--trials N`,
`--page map|search|trials` and `--light`.

## The console

- **Map:** the area from above. Each cell has its terrain's colour, warmed
  by how much of the remaining probability it holds. Also drawn: the path
  flown, the planner's next waypoint (dashed), the camera's footprint, the
  base, where the hiker was last seen (yellow ring), and the no-fly band.
  The hiker is drawn once found, or at any time with **Show the hiker**.
  Cards give the flight time, the distance from base, the chance the search
  has found the hiker by now, and how much of what is left lies in the
  no-fly band.
- **Search:** charts, by minute, of the chance of having found the hiker,
  the battery, the spread of the probability map (in bits), and the no-fly
  band's share of what is left.
- **Trials:** searches the scenario once per seed (1 to 40 seeds) with each
  of three drones: greedy and supervised, lawnmower and supervised, and
  greedy without the supervisor. It charts how many each found within 10
  minutes, their median time to find, and how many drones were lost, and
  lists every search.
- **Sidebar and toolbar:** the four scenarios; the planner and the
  supervisor switch; the mission log; **Fly**/**Pause**, **1 tick**,
  **1 min**, **Reset**; the seed, which places the hiker; and the frames per
  tick. Changing the scenario, the planner, the supervisor switch or the
  seed starts a new search. Changing the scenario also clears the trials.

## The model

| Part | What it does |
|---|---|
| Area | 1000 m by 700 m in 25 m cells (40 by 28). There are four scenarios: the hiker off the trail, lost in the forest, by the lake, and far from base. Each scenario's ground is always laid out from the same seed. A cliff band in the north-east corner (columns 30 to 39, rows 0 to 7) is no-fly. |
| Prior | The terrain's weight times a Gaussian (σ = 200 m) of the distance from where the hiker was last seen. A trail cell weighs 3, water 0, and every other cell 1. |
| Camera | Each tick the camera looks at the cells whose centres are within 40 m of the drone: 9 cells when the drone is over a cell's centre. If the hiker is in one of those cells, the look finds them with a chance that depends on the terrain: open ground 0.85, trail 0.9, forest 0.35, water 0, the cliffs 0.5. |
| Update | A cell that was looked at, where the hiker was not found, keeps the part of its probability that a look would have missed. The map is never renormalised: what it has lost is the chance that the search has found the hiker by now. |
| Greedy planner | Every 3 ticks it picks the cell, outside the no-fly band, where a look would remove the most probability per tick of flying there. |
| Lawnmower | Flies north-south strips 3 cells (75 m) apart, stopping short of the band. The camera's view is 80 m wide, so neighbouring strips overlap. |
| Supervisor | `supervise` returns `result<Pos, Override>`. It refuses a step into a no-fly cell, and the drone then tries to move along one axis only, or hovers. It also refuses a step that would leave less charge than flying home needs plus an 8% reserve, and the drone then turns home. |
| Battery | 0.3% a tick when flying (50 m in a 5 s tick, so 10 m/s) and 0.2% when hovering, which gives about 28 minutes of flight. |

## Results

These were measured with `compare.iris` on 2026-12-23. Each scenario was
searched with seeds 1 to 40, and each seed places the hiker by drawing from
the prior. The script asserts every total quoted here, so a change to the
model that moves them makes it fail. All the counts are out of 40.

| Scenario | Drone | Found within 5 / 10 / 20 min | Found in all | Median minutes to find | Landed, not found | Lost |
|---|---|---|---|---|---|---|
| Hiker off the trail | greedy | 21 / 30 / 37 | 39 | 4.6 | 1 | 0 |
| | lawnmower | 2 / 19 / 35 | 35 | 9.3 | 5 | 0 |
| | greedy, no supervisor | 21 / 30 / 37 | 39 | 4.6 | 0 | 1 |
| Lost in the forest | greedy | 16 / 27 / 32 | 35 | 5.3 | 5 | 0 |
| | lawnmower | 2 / 14 / 29 | 29 | 10.3 | 11 | 0 |
| | greedy, no supervisor | 16 / 27 / 32 | 35 | 5.3 | 0 | 5 |
| By the lake | greedy | 22 / 30 / 37 | 38 | 4.4 | 2 | 0 |
| | lawnmower | 7 / 26 / 36 | 36 | 8.2 | 4 | 0 |
| | greedy, no supervisor | 22 / 30 / 37 | 39 | 4.6 | 0 | 1 |
| Far from base | greedy | 20 / 30 / 40 | 40 | 5.3 | 0 | 0 |
| | lawnmower | 7 / 22 / 38 | 38 | 9.8 | 2 | 0 |
| | greedy, no supervisor | 20 / 30 / 40 | 40 | 5.3 | 0 | 0 |
| Off the trail, but the hiker anywhere on land | greedy | 10 / 21 / 32 | 32 | 7.2 | 8 | 0 |
| | lawnmower | 10 / 19 / 37 | 37 | 9.2 | 3 | 0 |

The tests in `selftest.iris` and `compare.iris` contain the asserts behind
every claim below. **Verified** means it ran this session on both backends,
with the same output on each.

- **When the prior is right, the greedy planner finds more hikers, and finds
  them sooner** (Verified). Over the 160 searches, greedy found 117 hikers
  within 10 minutes and the lawnmower 81. Greedy found 152 in all and the
  lawnmower 138, and greedy's median time to find was about half the
  lawnmower's in every scenario. *Limit:* this is the best case for a
  Bayesian planner. The hikers were placed by drawing from the same prior
  the planner searches by.
- **When the prior is wrong, the lawnmower finds more** (Verified, one
  scenario). With the hiker equally likely to be anywhere on land, the
  lawnmower found 37 of 40 and greedy 32. Greedy was still slightly ahead
  within 10 minutes, 21 against 19. *Limit:* only the first scenario was
  tried this way, with 40 seeds.
- **The supervisor kept every drone it flew, at the cost of one find**
  (Verified). Without it, 7 of the 160 greedy drones ran out of charge away
  from base, and drones spent 6 ticks over the no-fly band. In the 320
  supervised searches (greedy and lawnmower), no drone was lost and none
  entered the band. Every supervised drone that failed to find the hiker
  landed with at least 7.7% charge (`RESERVE - FLY_DRAIN`). The cost came
  by the lake, on seed 14. The supervisor turned the drone home, and it
  landed after 26.0 minutes with 8.0% charge. Without the supervisor, the
  drone found the hiker after 27.3 minutes, 82 m from base, with 3.4%
  charge: enough to fly home, but inside the reserve. Unsupervised drones
  found 153 hikers and supervised ones 152. *Limit:* these are the results
  of these 480 searches, not a proof. The return rule assumes a straight
  flight home at the planned speed, with no wind.

## Verification

| Check | Result |
|---|---|
| `selftest.iris` | Passes natively, with no leaks under `IRIS_LEAK_CHECK=1`, and on the interpreter (`IRIS_FORCE_INTERP=1`), with identical output. It took 2.5 s natively and 495 s on the debug-build interpreter. |
| `compare.iris` | Passes natively (about 4 s), with no leaks, and on the interpreter (45 minutes, 25 MB). It asserts every total in the results table, and the output the interpreter run kept matched the native output line for line. |
| App tests (`iris test main.iris`) | 5 of 5 pass natively with no leaks, and 5 of 5 on the interpreter (38 s, peak 1.3 GB). The tests lay out the three pages; drive every control by clicking it; fly seed 4 to its end from the toolbar (it lands at 25.8 minutes after 3 no-fly refusals and 1 low-battery turn); run a trial and check it against the same search flown on the Map page; and count the map's draw commands frame by frame. |
| Snapshot | One frame (`--seed 4 --ticks 90 --show-hiker`) is byte-identical when drawn natively and on the interpreter. |
| Mutants | Each change below was made to a copy of the project, and each was caught by the check named. Without the low-battery rule, `compare.iris` and `selftest.iris` fail. Without the no-fly rule, `compare.iris` fails. With looks that never lower the map, `compare.iris` fails: the greedy drone hovers until the 400-tick limit. If the app ignores the planner tabs, the controls test fails. Without the line to the waypoint, the frames test fails. |

## IRIS in this project

- **Choice types with payloads**: `Terrain`, `Planner`, `Phase` (`Found(tick)`,
  `Landed(tick)`, `Lost(tick)`), `Override` (`LowBattery(charge)`,
  `NoFly(cell)`), `Placement`, `Drone` and `Page`. Every one is taken apart
  with an exhaustive `when`.
- **`result<Pos, Override>`**: the supervisor's verdict is a value, matched
  where it is used. A refusal cannot be ignored without the code saying so.
- **Value records**: `copy record Pos` and `copy record Rng`. A random
  number generator is threaded through calls, so every search is
  reproducible from its seed.
- **Ownership**: the mission is passed by value and returned updated
  (`mission_step(m: Mission) -> Mission`), and read through borrows
  (`&Mission`). The move checker rejects any use of a mission after it has
  been moved.
- **`std.ui_studio`**: stat cards, line and bar charts, a data grid with a
  viewport, tabs, nav items, toggles, steppers, a split pane, a modal,
  banners and toasts. The map is drawn with `draw_cmd_*` calls over the
  `map` card.

## Files

| File | Contents |
|---|---|
| `search.iris` | The area, prior, camera, update, planners, supervisor and missions. |
| `selftest.iris` | Asserted checks of each part, with the arithmetic in comments. |
| `compare.iris` | The trials behind the results table. |
| `view.iris` | The console's state, widgets, map canvas and event handling. |
| `main.iris` | The frame loop, the snapshot flags, and 5 app tests. |
