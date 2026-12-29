# Roadmap

The current version is **1.1.0-rc7**, a release candidate. Language features are frozen;
what changes now is correctness, compatibility, reliability and installation.
[The changelog](CHANGELOG.md) tells what has been done, version by version.

## Before the stable release

The [stability policy](STABILITY.md#evidence-for-stable-promotion) lists the evidence that
a stable release needs. These parts are still open:

- **Installed programs on every platform:** checks of the packages on Linux, Windows and
  macOS, each for x86-64 and ARM64.
- **Signed packages** for Windows and macOS.
- **Reviews or contributions from at least three people outside the project.**
- **[Known limitations](known-issues.md#current-open-limitations-2026-12-26)** that need
  hardware: ROS 2 on macOS and on a real robot, GPU code on an NVIDIA card.

## After it

These are directions, not promises. [Where IRIS is going](direction.md) explains the first.

- Learning programs from the model to the control loop: streaming updates, precise timing,
  and tests on real hardware.
- The compiler as a service inside native programs, so that `std.meta` works there, too.
- Programs for WebAssembly beyond single functions, and work divided among several computers.
- An IRIS compiler written in IRIS.
- Verified self-evolution beyond policies: [the plan](research/self-evolving-software-and-ai-roadmap.md).
