# IRIS Evolution for Python

The Python package uses the native IRIS Evolution library through ctypes.
Use the library from the same IRIS candidate and the same CPU architecture
as your Python interpreter. The wheel contains the Python bindings only.

From the IRIS source directory on Windows, build and test the bindings in
an active Python virtual environment.

```powershell
cargo build --release --locked -p iris_ffi
$env:IRIS_EVOLUTION_LIB = (Resolve-Path target/release/iris_evolution.dll).Path
python -m pip install ./bindings/python
python -m unittest discover -s bindings/python/tests
```

With a Windows candidate archive, set `IRIS_EVOLUTION_LIB` to the full path
of `bin/iris_evolution.dll` from the extracted archive. On Linux or macOS
use the path to `libiris_evolution.so` or `libiris_evolution.dylib`.

```python
from iris_evolution import EvolutionarySearch

search = EvolutionarySearch(pop_size=35, generations=25, seed=123)
for x in (0, 1, 5, -4):
    search.add_case(x, x)
genome = search.run()
print(genome.to_python())
print(genome.eval(8))
```

The final input is held out of the training examples. A good score on the
four examples alone cannot establish the result for every input.
