# The Benchmarks Game programs, and six more

The ten programs of the [Computer Language Benchmarks Game](https://benchmarksgame-team.pages.debian.net/benchmarksgame/)
and six others, written the same way in IRIS, C, Rust and Python.

<!-- results -->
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
