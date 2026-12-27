# IRIS and other languages

Seven small programs, written the same way in C, Rust, IRIS, Go, JavaScript and Python. The numbers show where IRIS
is close to C, and where it isn't.

<!-- results -->
<!-- end of results -->

## What is measured

- **The whole program,** from its start to its end, as you would notice it. `start` shows how much of that is only starting.
- Every program is built once and run once to warm up. Then the programs of a row take turns in random order.
- All six versions have to print the same result. If one doesn't, the run stops without writing any numbers.

## What to keep in mind

- **One computer, small programs.** On another machine, or with a real application, the order can change.
- **The versions follow the same steps,** and are not tuned for each language. Python would use NumPy for the matrices,
  and every language has a faster sort in its library.
- **IRIS checks more than C.** It stops on integer overflow and on an index outside a list; C does neither. Go,
  JavaScript, Python and Rust check the index as well. Built like this, Rust doesn't check for overflow.
- **`record` is the weak spot of IRIS.** Changing a field makes a new record, which costs a memory allocation
  ([known issue 325](../../docs/known-issues.md)). Local variables or a list avoid it.
- Memory is what Windows counts for the whole process, with the language's own runtime.

## Running it

```sh
cargo build --release
python benchmarks/official/runner.py
```

It needs `clang`; other languages that aren't installed are left out. `--runs N` changes how often each program is
timed, `--iris PATH` picks another compiler, and `--dry-run` prints the results without changing any file. Close other
programs first. All single times are in [benchmark_results.json](benchmark_results.json).

The programs of the Benchmarks Game are [next door](../clbg/README.md), in C, Rust, IRIS and Python.

The programs are in [suites/](suites). To measure your own IRIS program, use `iris bench FILE`.
