# IRIS and other languages

Seven small programs, written the same way in C, Rust, IRIS, Go, JavaScript and Python. The numbers show where IRIS
is close to C, and where it isn't.

<!-- results -->

Measured on 2026-12-28 on an AMD Ryzen 7 5800HS with Radeon Graphics with Windows 11: the median of 15 runs, in milliseconds.

| Program | C | Rust | IRIS | Go | Node.js | Python |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Start and print one number | 5.4 | 6.0 | 6.9 | 7.3 | 41.9 | 22.6 |
| Recursive Fibonacci, fib(38) | 94.3 | 89.9 | 90.9 | 169.2 | 366.0 | 3,079.1 |
| Collatz sequences up to 500,000 | 51.0 | 51.5 | 52.3 | 84.1 | 729.4 | 2,887.3 |
| Sieve of Eratosthenes up to 100,000 | 5.9 | 6.2 | 7.1 | 7.7 | 44.0 | 28.2 |
| Multiply two 256 x 256 matrices of 64-bit floats | 41.3 | 42.5 | 30.8 | 36.4 | 67.0 | 1,093.1 |
| Sort 100,000 numbers in place | 10.8 | 11.6 | 17.1 | 13.5 | 55.7 | 154.4 |
| Change two fields of a record 3 million times | 10.2 | 10.4 | 43.6 | 19.4 | 207.7 | 638.6 |

The same, compared with C. 2.0 means twice the time of C.

| Program | Rust | IRIS | Go | Node.js | Python |
| --- | ---: | ---: | ---: | ---: | ---: |
| start | 1.12 | 1.29 | 1.36 | 7.78 | 4.21 |
| fib | 0.95 | 0.96 | 1.79 | 3.88 | 32.65 |
| collatz | 1.01 | 1.03 | 1.65 | 14.31 | 56.66 |
| sieve | 1.07 | 1.22 | 1.31 | 7.51 | 4.81 |
| matmul | 1.03 | 0.74 | 0.88 | 1.62 | 26.45 |
| quicksort | 1.08 | 1.58 | 1.25 | 5.15 | 14.29 |
| record | 1.01 | 4.27 | 1.89 | 20.32 | 62.49 |

The most memory a program used, in MB.

| Program | C | Rust | IRIS | Go | Node.js | Python |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| start | 4.6 | 4.7 | 5.3 | 6.4 | 35.4 | 11.5 |
| fib | 4.6 | 4.7 | 5.3 | 6.4 | 37.1 | 11.5 |
| collatz | 4.6 | 4.7 | 5.3 | 6.4 | 38.2 | 11.6 |
| sieve | 5.1 | 5.2 | 6.2 | 7.2 | 38.3 | 12.4 |
| matmul | 5.9 | 6.0 | 7.7 | 7.8 | 41.9 | 19.2 |
| quicksort | 5.1 | 5.2 | 7.2 | 7.1 | 41.3 | 15.6 |
| record | 4.6 | 4.7 | 5.4 | 6.4 | 38.5 | 11.6 |

Compilers and settings: C: clang 23.1.1 (`-O3`); Rust: rustc 1.100.1 (`-C opt-level=3 -C codegen-units=1`); IRIS: iris 1.1.0-rc6 (`iris build`); Go: go1.27.5 (`go build`); Node.js: node v26.15.0; Python: CPython 3.15.3.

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
- **`record` is the weak spot of IRIS.** Before it changes a field, IRIS checks whether someone else holds the record,
  because that one must not see the change ([known issue 325](../../docs/known-issues.md)). C just writes. Local
  variables or a list avoid the check.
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
