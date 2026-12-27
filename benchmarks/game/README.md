# IRIS and the C programs of the Benchmarks Game

The ten programs of the [Computer Language Benchmarks Game](https://benchmarksgame-team.pages.debian.net/benchmarksgame/)
at its own sizes: IRIS against the C programs of that website, which are [here](c) unchanged.

<!-- results -->
<!-- end of results -->

## How it is measured

- **The C programs are built as on the website,** with gcc, `-O3`, `-march=native` and OpenMP. Many use threads and
  hand-written vector instructions. So does IRIS use threads, and LLVM finds the vectors by itself.
- **Every program has to be right first.** It prints the official output for the official small input, byte for byte,
  and at full size the same as the others. A program that doesn't is left out and named under the table.
- The four fastest C programs and IRIS then take turns in random order. The table has the middle of their times, start
  and end of the program included. The other C programs ran once.
- The output is thrown away, as on the website.

## What to keep in mind

- **These are not results of the Benchmarks Game,** which has nothing to do with this page. It measures on Linux with
  four cores. This is one laptop with Windows, and the order can be different elsewhere.
- **Windows needs a little help for the C programs:** [`on_windows.h`](c/on_windows.h) sets their input and output to
  plain bytes, which makes them faster, and has five functions that Windows lacks. The best C program for a task
  may be one of those that don't build here.
- **IRIS checks more.** It stops on an index outside a list, and on overflow where the program doesn't use
  `wrapping_add` and its relatives. C does neither.
- **Some IRIS programs win with an idea that C could use, too.** `nbody` tells how strongly two planets pull from the
  last three steps and corrects that with a short series, without a square root or a division; the fastest C program
  starts from an estimate of the processor. `spectralnorm` gets two quotients from one division. `binarytrees` shares
  out the trees of one depth among the threads, where the fastest C program shares out only the depths. So this page
  compares the programs as they are, not the two languages at their best.
- **`binarytrees` has no memory pool of its own,** as the rules ask. The IRIS program only builds and counts trees; the
  compiler finds that they need no reference counts and may be freed at once. The fastest C program calls a pool
  from a library.
- `pidigits` in C calls GMP, a library with inner loops in assembly. The IRIS program does the arithmetic itself, all
  of a step in one pass. With [`std.bigint`](../../docs/stdlib-reference.md#bigint), which is made for every kind of
  calculation, the same digits take much longer.
- `regexredux` in C uses PCRE2, which compiles each pattern. IRIS uses its own patterns, in which no search can hang.

## Running it

```sh
cargo build --release
pacman -S mingw-w64-ucrt-x86_64-{gcc,libgomp,gmp,pcre2,apr}   # in MSYS2
python benchmarks/game/runner.py
```

It takes about ten minutes, 2 GB of disk space and 4 GB of memory. Close other programs first. `--tasks fasta nbody`
measures some of them and leaves this page alone. All numbers are in [results.json](results.json).

The [other](../official/README.md) [two](../clbg/README.md) comparisons are smaller and have Rust, Go, JavaScript and
Python, too.
