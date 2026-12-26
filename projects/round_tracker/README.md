# Round tracker

Finds round things such as balls, coins and plates in a camera picture, gives each one a number, keeps
that number while the thing is hidden or away, and follows one of them by itself. Everything is IRIS:
the finder is written out, with no trained model and no other library.

```bash
iris run projects/round_tracker/main.iris                          # the demonstration: twenty balls
iris run projects/round_tracker/main.iris -- --camera 0            # the first camera of this computer
iris run projects/round_tracker/main.iris -- --balls               # a room with four bouncing balls
iris run projects/round_tracker/main.iris -- --camera 0 --bench 60 # measures your camera for a minute
```

You can also switch the source in the window. Space pauses. Click a ball, or its line in the list, to
select it: its path turns red. White means in sight, amber means out of sight and only expected. A path is
thin and dashed where the ball was hidden.

Pictures from a camera stay in memory. Nothing is saved or sent.

## What it does by itself

1. **Finds.** Edges vote for the middle of a circle. A circle is fitted around the best places and gets a score for
   how much of its rim is there. Squares and triangles fail that.
2. **Keeps numbers.** A Kalman filter for each ball (`std.uncertainty`) says where to look next. Clear finds are
   matched first; a less certain one may continue a track but never starts one. Two finds of one ball become one.
3. **Remembers.** A hidden ball keeps its number for 2.4 seconds. After that the track is completed, and for five
   minutes a ball with the same colour and size gets its old number back.
4. **Follows.** It prefers what is large, steady and moving, stays with its choice for a few seconds, and says why.

## The demonstration

Twenty balls cross a drawn room in 67 seconds, two or three at a time. They bounce, pass behind a pillar
and in front of each other, and four of them come back. **The room is drawn; the results are not.** The finder and
the tracker get only the finished picture and know nothing about where the balls are.

The first number is `OBJ-0199` because the program starts to count there. It doesn't mean that 198 things were seen before.
Twenty balls make the last one `OBJ-0218`, if the tracker neither loses nor invents one. `--first 1` starts at 1.

## Measured

On Windows with an 8-core Ryzen, native code. Repeat it with `bench.iris` and `main.iris -- --bench 60`; `--json FILE` saves
the figures.

**Against the truth,** 2,010 pictures for each column. A px is one of the small picture, which is 192 wide; in a
picture 1920 wide it is ten.

| | Clean picture | Webcam noise | Noise, blurred wall | Noise, cluttered wall |
| --- | --- | --- | --- | --- |
| **A.** Number kept while hidden behind the pillar | 26 of 26 | 26 of 26 | 26 of 26 | 26 of 26 |
| **B.** Number found again after leaving the picture | 4 of 4 | 4 of 4 | 4 of 4 | 4 of 4 |
| Number changed while in sight | 0 | 0 | 0 | 0 |
| **C.** Balls found | 94.5% | 94.8% | 93.8% | 90.7% |
| Boxes around something else | 0 | 0 | 0 | 0 |
| Tracking accuracy (MOTA, 1 is perfect) | 0.945 | 0.948 | 0.938 | 0.907 |
| Overlap with the true box | 99.1% | 99.1% | 99.1% | 99.0% |
| Box off the true middle by | 0.037 px | 0.040 px | 0.061 px | 0.074 px |
| Drift across / down | -0.001 / -0.002 px | -0.002 / -0.001 px | -0.001 / -0.003 px | -0.005 / -0.001 px |
| Shaking of a moving ball (before tracking) | 0.062 px (0.047) | 0.066 px (0.054) | 0.080 px (0.075) | 0.099 px (0.089) |
| Shaking of a still ball (before tracking) | 0.004 px (0.008) | 0.012 px (0.022) | 0.020 px (0.037) | 0.017 px (0.036) |
| **D.** Finding, mean (95% below) | 1.68 (2.01) ms | 1.82 (2.14) ms | 4.70 (5.42) ms | 4.62 (4.90) ms |
| Tracking, mean | 0.039 ms | 0.039 ms | 0.060 ms | 0.045 ms |

In each column the numbers ran from `OBJ-0199` to `OBJ-0218`, and two or three tracks were active. Tracking steadies a
ball that lies still. For a moving one the finder alone is slightly steadier, because the filter needs a moment after
each bounce; what tracking gives there is the number. "Balls found" counts every ball of which at least half can be
seen, also while it is coming in.

**The window,** 60 seconds of the demonstration. A camera adds the waiting for its picture and taking it in:

| | |
| --- | --- |
| **D.** From the camera's hand-over to new places | 1.94 ms (95% below 2.39, longest 3.64) |
| of this: finding / tracking | 1.88 / 0.06 ms |
| **E.** Pictures a second | 63.2 |
| One step of the window, with drawing | 13.7 ms (95% below 15.1) |
| Processor, all 8 cores are 100% | 5.3% on average, 6.3% in the busiest second |
| Memory | 39 MB on average, 41 MB at most |

## Limits

- **No real camera was used for these figures.** With a camera, add the time that it needs to take a picture and hand it
  over: the program cannot see that part. Nobody knows the true places there, so only times and load are measured.
- The noise, the blur and the cluttered wall are drawn too. Real pictures have reflections, shadows and motion blur, and will be harder.
- It works on a picture of 192 by 108 points, so a ball must be about 4% to 27% of the width. The sliders change this.
- It sees outlines, not things: a clock, a wheel or a printed circle counts as well. A ball seen as a clear ellipse does not.
- **It knows a ball again by colour and size only.** Two balls that look the same can swap numbers when they come back.
- It moves only the close-up in the window. It controls no motor or camera mount.

## Files

| File | Part |
| --- | --- |
| [detect.iris](detect.iris) | The finder |
| [track.iris](track.iris) | One track for each ball, and the memory of those that left |
| [pilot.iris](pilot.iris) | What to follow, and the close-up |
| [camera.iris](camera.iris) | Pictures from a camera |
| [scene.iris](scene.iris), [show.iris](show.iris) | The drawn room and the demonstration |
| [score.iris](score.iris), [bench.iris](bench.iris) | Scores against the truth |
| [timing.iris](timing.iris) | Latency, processor and memory, with `std.telemetry` |
| [app.iris](app.iris), [view.iris](view.iris), [main.iris](main.iris) | State, window and main loop |

## Tests

```bash
cargo test --test round_tracker
```

They run the whole demonstration twice, once clean and once with webcam noise in front of the cluttered wall. They fail
if a number is lost, changed or invented, if a box is wrong, or if a ball shakes too much. The blurred wall gets
only a short run, so its column is measured but not guarded.
