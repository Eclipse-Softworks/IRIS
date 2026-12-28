# The Benchmarks Game programs, and six more

The ten programs of the [Computer Language Benchmarks Game](https://benchmarksgame-team.pages.debian.net/benchmarksgame/)
and six others, written the same way in IRIS, C, Rust and Python.

<!-- results -->

Measured on 2026-12-28 on an AMD Ryzen 7 5800HS with Radeon Graphics with IRIS 1.1.0-rc6: the median of 30 runs of the compiled programs and 3 of Python, in milliseconds.

| Program | C | Rust | IRIS | Python | IRIS / C | Memory of C / IRIS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Recursive Fibonacci, fib(38) | 96.4 | 91.4 | 92.9 | 3,303.5 | 0.96 | 5 / 5 MB |
| Collatz sequences up to 500,000 | 52.1 | 52.7 | 53.8 | 3,122.0 | 1.03 | 5 / 5 MB |
| Sieve of Eratosthenes up to 100,000 | 6.9 | 7.5 | 8.5 | 29.9 | 1.22 | 5 / 6 MB |
| Multiply two 256 x 256 matrices of 64-bit floats | 47.0 | 51.9 | 39.7 | 1,190.9 | 0.85 | 6 / 8 MB |
| Sort 100,000 numbers in place | 11.9 | 13.5 | 18.3 | 159.7 | 1.53 | 5 / 7 MB |
| N-body: five planets, 5,000,000 steps | 308.3 | 309.1 | 311.4 | 31,873.1 | 1.01 | 5 / 5 MB |
| Mandelbrot, 2,000 x 2,000 points | 207.7 | 208.0 | 215.9 | 9,851.8 | 1.04 | 5 / 5 MB |
| Spectral norm, N = 2,000 | 174.9 | 176.1 | 176.4 | 20,768.1 | 1.01 | 5 / 6 MB |
| Binary trees, depth 15 | 236.3 | 259.2 | 21.6 | 644.6 | 0.09 | 8 / 6 MB |
| Fannkuch-redux, N = 10 | 160.9 | 161.3 | 167.3 | 5,100.6 | 1.04 | 5 / 5 MB |
| Count 200,000 text keys in a map | 24.0 | 45.4 | 20.1 | 63.7 | 0.84 | 6 / 8 MB |
| Fasta: make 10,000,000 letters of DNA | 141.5 | 169.7 | 329.5 | 2,559.9 | 2.33 | 14 / 134 MB |
| Reverse-complement of 10,000,000 letters | 139.2 | 165.4 | 328.3 | 2,667.6 | 2.36 | 14 / 109 MB |
| K-nucleotide: count pieces of 1,000,000 letters | 60.8 | 93.1 | 78.3 | 986.2 | 1.29 | 18 / 20 MB |
| Pidigits: 3,000 digits of pi | 572.9 | 583.4 | 689.1 | 204.4 | 1.20 | 5 / 10 MB |
| Regex-redux: 14 patterns in 500,000 letters | 35.8 | - | 129.3 | 226.8 | 3.61 | 7 / 72 MB |

<!-- end of results -->

## What to keep in mind

- **Not the numbers of that website.** The sizes here are smaller, and each program makes its own input and prints a short
  checksum instead of the whole output. Compare the languages in this table with each other only.
- Every version has to print the same result, or it does not count.
- Each language uses what it has for the job. For `pidigits` IRIS has `std.bigint` and Python its own whole numbers; C and
  Rust have neither, so their programs write out the few steps they need. For `regex_redux` C uses PCRE2 with its
  compiler. Rust's library has no regular expressions, so there is no Rust version.
- C and Rust are built for this processor, with `-O3 -mavx2` and `target-cpu=native`. IRIS checks for overflow and for
  an index outside a list; C does neither.
- Python runs a few times only, for a rough idea.

## Running it

```sh
cargo build --release
python benchmarks/clbg/runner.py
```

It needs Windows, `clang`, `rustc`, and PCRE2 for `regex_redux`
(`pacman -S mingw-w64-ucrt-x86_64-pcre2`). `--suites fasta pidigits` runs some of them and leaves this page
alone. `python benchmarks/clbg/transparency.py` then writes what the compilers made of the programs to
[optimization-transparency.md](../../docs/optimization-transparency.md).

[The other comparison](../official/README.md) has Go and JavaScript too.
