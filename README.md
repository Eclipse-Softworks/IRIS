# IRIS

[![CI](https://github.com/Eclipse-Softworks/IRIS/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/Eclipse-Softworks/IRIS/actions/workflows/ci.yml)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![VS Code extension](https://img.shields.io/badge/VS_Code-1.4.0-007ACC.svg)](vscode-iris/README.md)

IRIS is a statically typed programming language for programs that calculate, control and
learn. It compiles to native code through LLVM, and runs the same program in an interpreter
when you want to look at every step. The name stands for *Intermediate Representation for
Intelligent Systems*.

```iris
choice Reading { Distance(f64), Lost(str) }

record Robot { speed: f64, limit: f64 }

impl Robot {
    def react(self: &Robot, reading: Reading) -> Robot {
        val speed = when reading {
            Reading.Distance(d) if d < 0.5 => 0.0,
            Reading.Distance(d) => min(self.limit, d),
            Reading.Lost(_) => self.speed / 2.0,
        }
        return Robot { speed: speed, limit: self.limit }
    }
}

def main() -> i64 {
    var robot = Robot { speed: 1.0, limit: 1.5 }
    for reading in [Reading.Distance(4.0), Reading.Lost("dust"), Reading.Distance(0.2)] {
        robot = robot.react(reading)
        println(f"driving at {robot.speed:.2f} m/s")
    }
    return 0
}
```

**Version 1.1.0-rc8 is a release candidate.** The language and its library are
[frozen](docs/STABILITY.md#final-stabilization) until 1.1: what is left is correctness, speed
and installation. The packages are not signed yet, so Windows and macOS ask before the first
start.

## Install

The installer puts the compiler, LLVM 23.1.1 and everything else into `~/.iris`. It needs no
administrator rights and no other tools.

**Linux and macOS**

```bash
curl -fsSL https://raw.githubusercontent.com/Eclipse-Softworks/IRIS/v1.1.0-rc8/installer/install.sh | bash -s -- --version v1.1.0-rc8
```

**Windows**, in PowerShell

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/Eclipse-Softworks/IRIS/v1.1.0-rc8/installer/install.ps1))) -Version v1.1.0-rc8
```

There are also `.deb`, `.rpm`, `.pkg`, `.dmg` and `.exe` installers on the
[release page](https://github.com/Eclipse-Softworks/IRIS/releases/tag/v1.1.0-rc8). [Homebrew and
Scoop](docs/BOOK.md#12-installation-and-toolchain-health) have this version, too. Without a version
the scripts give the latest finished release, which is older.

Then:

```bash
iris doctor                 # is everything in place? --fix installs what is missing
iris new app hello          # other templates: cli, server, ros2, controller, ui
cd hello
iris run main.iris
iris test
```

[Getting started](docs/getting-started.md) goes on from here, and the
[VS Code extension](vscode-iris/README.md) has completion, errors while you type and a debugger
that also steps backwards.

## What is in it

**A type system that catches mistakes early.** Records, choices with values, options and
results with `?`, traits, generics, exhaustive `when`. Values have one owner, as in Rust: a
value that was given away cannot be used again by mistake. What a function does to the
outside world can be declared and checked (`effect fs, io`).

**Fast programs.** In the ten programs of the Benchmarks Game, at that website's own sizes, IRIS
was faster than the fastest C program there in all ten: by about a tenth in three of them, and in
less than half the time in two. That was on one laptop with Windows on 28 December 2026, and some of these programs
win with an idea that C could use, too. In 16 smaller programs on one thread most take about as
long as in C, and the slowest 3.6 times as long. [All numbers and how they were
measured](benchmarks/game/README.md).

**Threads and channels.** `spawn`, `par for`, channels, atomics, `async` and `await`. The compiler
refuses the usual ways in which threads spoil each other's data.

**Learning built in.** `tape`, `backward` and `grad` differentiate ordinary functions with loops
and branches:

```iris
def loss(weight: f64) -> f64 {
    var sum = 0.0
    for x in [1.0, 2.0, 3.0] { sum += (weight * x - 2.0 * x) * (weight * x - 2.0 * x) }
    return sum
}

def main() -> i64 {
    var weight = 0.0
    for _ in 0..50 {
        val w = tape(weight)
        backward(loss(w));
        weight -= 0.02 * grad(w)
    }
    println(f"learned {weight:.3f}")
    return 0
}
```

The library has neural networks, classic methods, reinforcement learning and tensors, and loads ONNX
Runtime, TensorFlow or LibTorch when a program [asks for them](docs/ml-backends.md).

**Windows, robots and small chips.** Native windows without a browser, a
[ROS 2 client](docs/ros2-build.md) with topics, services, actions and transforms, and
[code without an operating system](docs/embedded.md) for Arduino Uno, Cortex-M and ESP32. These
build a proof that the program never asks for memory.

**Programs that improve while they run.** A new version of a function or a whole service, written by
a person or found by a search, replaces the old one between two calls and keeps its state. Before
that it has to pass [seven gates](docs/governed-evolution.md): the compiler, limits, tests, a rollback
probe, safety rules it cannot touch, a comparison with the running version, and activation. With a
*judge* it also solves fresh tasks that nobody could know before, so learning the test cases by heart
does not help. If the results get worse in service, the swap is undone. Every decision is in a log
whose entries are chained by hashes.

**The rest of a day's work.** 67 library modules, among them files, HTTP, TLS, JSON, CSV, SQLite,
regular expressions, whole numbers of any size and [more](docs/stdlib-reference.md). C libraries can be
called directly, and `iris bindgen` writes the declarations from a header.

## Tools

| | |
|---|---|
| `iris run`, `build`, `watch`, `repl` | run, build a program, run again on each save, try things out |
| `iris check`, `test`, `fmt`, `docs` | errors without building, tests, layout, documentation |
| `iris explain E0382` | what an error means and how to correct it |
| `iris profile`, `bench`, `bug-report` | where the time goes, how much it is, a report that is complete |
| `iris evolve`, `evolve-search`, `evolve-live`, `evolve-serve` | new versions of running programs |
| `iris pkg`, `bundle`, `bindgen`, `embedded` | packages, programs to give away, C headers, small chips |

`iris --help` lists all of them.

## Learn

| | |
|---|---|
| [The book](docs/BOOK.md) | from the first program to robots and evolution, also as a [page to read offline](docs/The-IRIS-Programming-Language.html) |
| [Examples](examples/README.md) | ten steps with small programs |
| [Projects](projects/README.md) | over 50 larger ones: a flight controller, an intrusion detector, a quantum simulator, a trader |
| [Library](docs/stdlib-reference.md) and [specification](docs/SPEC.md) | every function, and the exact rules |
| [Known issues](docs/known-issues.md) and [changelog](docs/CHANGELOG.md) | what does not work yet, and what changed |

[docs/README.md](docs/README.md) lists all documents.

## Platforms

| | Compiler and native programs | Checked by |
|---|---|---|
| Windows x64, Linux and macOS on x64 and ARM64 | yes | all tests |
| Windows ARM64 | a package is built | nothing: it was never run |

## Build it yourself

With Rust 1.88 or newer:

```bash
git clone https://github.com/Eclipse-Softworks/IRIS.git
cd IRIS
cargo build --release --locked
cargo test --lib
```

The [requirements](docs/REQUIREMENTS.md) say what else native programs need on each system.

## Take part

Bug reports, documentation, tests and code are welcome. [The contributing
guide](docs/CONTRIBUTING.md) leads to a first pull request, and
[Discussions](https://github.com/Eclipse-Softworks/IRIS/discussions) are the place for questions. The
[code of conduct](docs/CODE_OF_CONDUCT.md) applies everywhere. Please report security problems
[in private](.github/SECURITY.md).

IRIS is licensed under the [Apache License 2.0](LICENSE).
