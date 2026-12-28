# Security

## Supported versions

Fixes go into the newest release or release candidate. Older versions get none, so please
update first.

## Report a problem

Please **don't open a public issue**. [Report it in private on GitHub](https://github.com/Eclipse-Softworks/IRIS/security/advisories/new)
and say

1. what is wrong and what someone could do with it,
2. how to see it: a program, a command and the version from `iris --version`,
3. how it could be fixed, if you know.

You get a first answer within a few days. We agree with you on when to publish the problem, and
name you in the advisory if you like.

## What counts

- The compiler and the interpreter, also when they only check or format a file
- The sandbox and the security policy, and the gates of `iris evolve`
- The runtime and the standard library in native programs
- `iris pkg`, the installers, the packages and the release workflow
- The VS Code extension

A program that does what its author wrote is not a security problem of IRIS, and
`iris evolve-unrestricted` leaves out the gates on purpose. Please report problems in other
libraries to their authors; tell us, too, if IRIS makes them worse.
[Known issues](../docs/known-issues.md) lists the limits of the sandbox.
