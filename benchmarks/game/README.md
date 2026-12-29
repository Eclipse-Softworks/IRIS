# IRIS and the C programs of the Benchmarks Game

The ten programs of the [Computer Language Benchmarks Game](https://benchmarksgame-team.pages.debian.net/benchmarksgame/)
at its own sizes, comparing IRIS with the [C programs](c) from the website.

The 28 December 2026 measurements used the original C sources. Since then,
`knucleotide-gcc-1.c` checks for truncated output and `mandelbrot-gcc-1.c` checks
image dimensions and buffer sizes. The latter accepts positive widths divisible
by eight, including both benchmark sizes.

<!-- results -->
IRIS is faster than the fastest C program in 10 of 10. Medians of 9 runs or more on 2026-12-28: AMD Ryzen 7 5800HS with Radeon Graphics, 16 threads, Windows 10.0.26300, iris 1.1.0-rc6, gcc 16.2.0.

| Program | Size | IRIS | Fastest C | | Of its time | Processor time, IRIS / C | Memory, IRIS / C |
|---|--:|--:|--:|---|--:|--:|--:|
| `fannkuchredux` flip the numbers of every permutation | 12 | **0.545 s** | 0.616 s | #6 | 89% | 8.1 / 7.2 s | 9 / 6 MB |
| `nbody` move the sun and four planets | 50,000,000 | **1.166 s** | 1.302 s | #9 | 90% | 1.2 / 1.3 s | 6 / 5 MB |
| `spectralnorm` largest singular value of a matrix | 5,500 | **0.039 s** | 0.059 s | #2 | 66% | 0.5 / 0.8 s | 12 / 6 MB |
| `mandelbrot` picture of the mandelbrot set | 16,000 | **0.232 s** | 0.254 s | #5 | 92% | 3.3 / 3.7 s | 46 / 39 MB |
| `fasta` write long dna sequences | 25,000,000 | **0.122 s** | 0.572 s | #3 | 21% | 1.1 / 0.6 s | 43 / 5 MB |
| `knucleotide` count pieces of dna in a hash table | 25,000,000 | **1.332 s** | 1.940 s | #1 | 69% | 11.0 / 5.7 s | 386 / 140 MB |
| `revcomp` write the other strand of dna, backwards | 100,000,000 | **0.385 s** | 0.514 s | #9 | 75% | 1.9 / 0.8 s | 1032 / 543 MB |
| `regexredux` search and replace with patterns | 5,000,000 | **0.279 s** | 0.613 s | #5 | 45% | 2.3 / 2.4 s | 223 / 161 MB |
| `pidigits` digits of pi with large whole numbers | 10,000 | **0.328 s** | 0.437 s | #2 | 75% | 0.3 / 0.4 s | 7 / 6 MB |
| `binarytrees` build and count very many trees | 21 | **0.357 s** | 0.451 s | #2 | 79% | 4.3 / 2.5 s | 119 / 192 MB |

<details><summary>Every C program</summary>

| Program | IRIS | C, the number is that of the website |
|---|--:|---|
| `fannkuchredux` | 0.545 s | #6 0.62 s, #5 2.05 s, #2 8.16 s, #4 11.52 s, #3 27.29 s, #8 28.24 s, #1 28.41 s |
| `nbody` | 1.166 s | #9 1.30 s, #4 2.21 s, #6 2.23 s, #1 2.27 s, #3 2.35 s, #2 2.35 s, #8 2.37 s, #5 2.37 s, #7 2.81 s |
| `spectralnorm` | 0.039 s | #2 0.06 s, #7 0.10 s, #3 0.14 s, #6 0.18 s, #5 0.22 s, #8 0.83 s |
| `mandelbrot` | 0.232 s | #5 0.25 s, #6 0.27 s, #4 0.58 s, #1 0.96 s, #9 1.49 s, #3 1.83 s, #8 12.85 s |
| `fasta` | 0.122 s | #3 0.57 s, #7 0.60 s, #6 2.23 s, #2 2.92 s, #5 3.48 s, #1 3.62 s, #8 7.35 s |
| `knucleotide` | 1.332 s | #1 1.94 s |
| `revcomp` | 0.385 s | #9 0.51 s, #7 0.52 s, #6 1.01 s, #2 1.02 s, #4 6.68 s, #5 77.14 s |
| `regexredux` | 0.279 s | #5 0.61 s |
| `pidigits` | 0.328 s | #2 0.44 s, #1 0.44 s |
| `binarytrees` | 0.357 s | #2 0.45 s, #5 4.45 s, #1 19.75 s |



</details>
<!-- end of results -->

## How it is measured

- **The C programs are built as on the website,** with gcc, `-O3`, `-march=native` and OpenMP. Many use threads and
  hand-written vector instructions. So does IRIS use threads, and LLVM finds the vectors by itself.
- **Every program has to be right first.** It prints the official output for the official small input, byte for byte,
  and at full size the same as the others. A program that doesn't is left out and named under the table.
- The four fastest C programs and IRIS then take turns in random order, nine times each and more often when they are
  short, up to 60 times. The table has the middle of their times, start and end of the program included. The other C
  programs ran once.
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
  out the trees of one depth among the threads, where the fastest C program shares out only the depths. `knucleotide`
  divides the count of a long piece among eight threads; in the C program one thread does it alone. So this page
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

It takes about 20 minutes, 2 GB of disk space and 4 GB of memory. Close other programs first. `--tasks fasta nbody`
measures these two again. The page then changes only if the other results are of the same day, computer and compiler.
All numbers are in [results.json](results.json).

The [other](../official/README.md) [two](../clbg/README.md) comparisons are smaller and have Rust, Go, JavaScript and
Python, too.
