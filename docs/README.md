# Documentation

## Learn IRIS

| Document | What it is for |
|---|---|
| [Getting started](getting-started.md) | Install or build IRIS, start a project, set up the editor |
| [The book](BOOK.md) | The language from the first program to native windows, robots and evolution. Also as a [page to read offline](The-IRIS-Programming-Language.html); [how it is built](book/README.md) |
| [Language reference](language-reference.md) | Syntax, types and commands in short |
| [Standard library](stdlib-reference.md) | Every module and function |

## Look something up

| Document | What it is for |
|---|---|
| [Specification](SPEC.md) | The language, exactly |
| [Requirements](REQUIREMENTS.md) | Systems, LLVM and other tools |
| [Memory management](memory-management.md) | Reference counts, `drop`, and frame pools |
| [Known issues](known-issues.md) | Current limits, and a log of the defects that were found |
| [Changelog](CHANGELOG.md) | What changed |

## Build with it

| Document | What it is for |
|---|---|
| [Governed evolution](governed-evolution.md) | Programs that change while they run: gates, constitutions, audit logs |
| [Microcontrollers](embedded.md) | Programs without an allocator |
| [ROS 2](ros2-build.md) | The bridge to rclcpp |
| [Models](ml-backends.md) | ONNX Runtime, TensorFlow and LibTorch |
| [Metaprogramming, networking and language models](metaprogramming-networking-llm.md) | `std.meta`, `std.net`, `std.http` and `std.llm` |

## The project

| Document | What it is for |
|---|---|
| [Where IRIS is going](direction.md) and [roadmap](ROADMAP.md) | Purpose and plans |
| [Stability policy](STABILITY.md) | What may change, and what a stable release needs |
| [Contributing](CONTRIBUTING.md) and [code of conduct](CODE_OF_CONDUCT.md) | How to take part |
| [Releasing](RELEASING.md), [verifying the candidate](rc6-verification.md) and [its results](rc6-stabilization.md) | For maintainers |

`rc6-language.txt` and `stdlib-api.txt` list the frozen language and library. Tests compare
the compiler with them.

[research/](research) has essays about software that evolves; they mix what exists with what
does not yet. [history/](history) has reviews of earlier versions, kept as they were written.
