# Tools

## For development

| Tool | What it does |
|---|---|
| `iris_diff_runner.py` | Runs programs natively and in the interpreter, and reports differences |
| `iris_perf_gate.py` | Runs a benchmark several times and fails when it has become slower |
| `difftest_reduce.py` | Makes a failing generated program smaller ([how to use it](../docs/CONTRIBUTING.md)) |
| `sanitize_linux.sh` | The AddressSanitizer job of CI, in Docker |
| `verify_learning.py` | Checks the course in `examples/` on both backends |
| `verify_learning_scheduler.py`, `prepare_learning_robot.py` | Checks and data for the projects of these names |
| `ros2/` | Builds and tests the ROS 2 bridge on Linux, and lets it talk with other ROS 2 programs |
| `pcap_hunt.iris` | Searches a network recording for attacks |

```powershell
python tools/iris_diff_runner.py examples/01_basics/hello.iris --iris target/debug/iris.exe
python tools/iris_perf_gate.py benches/binary_search_bench.iris --iris target/debug/iris.exe --runs 5
```

`IRIS_BIN` names another compiler than `target/debug/iris.exe`.

## Demonstrations

These are experiments, not part of the toolchain. All of them simulate; none is evidence
about medicine, epidemics or real servers.

| Folder | What it shows |
|---|---|
| `crunch/` | Three simulations: three stars, two galaxies, a wind tunnel. `iris-crunch.py` runs these and the next ones |
| `human_problems/` | An epidemic, a hospital, a sequence alignment and properties of peptides; two of them also in Python to compare |
| `neural_dialogue/` | A small language model that learns from examples |
| `conversational_evolution/` | Dialogue rules with numbers that a search could change |
| `llm_governor_loop.py` | A language model proposes a policy, the gates of `iris evolve` test it |
