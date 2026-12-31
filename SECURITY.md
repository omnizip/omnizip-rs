# Security Policy

## Supported versions

Security fixes are provided for the latest published `omnizip` crate release on the `0.21.x` line and the matching `omnizip-ffi` cdylib releases.

## Reporting a vulnerability

Do not open a public issue for an unpatched vulnerability.

Report suspected vulnerabilities through GitHub private vulnerability reporting on this repository:
https://github.com/omnizip/omnizip-rs/security/advisories/new

Please include:

- affected crate/version and feature set;
- runtime or platform and how the code is used (library, CLI, FFI);
- a minimal reproducer or crafted input where possible;
- expected impact and any suggested mitigation.

Maintainers will acknowledge the report, investigate, and coordinate a fix and advisory through GitHub Security Advisories. Once a fix is available, the advisory is published and linked from the release notes.

## Scope

In scope: memory-safety bugs in the safe-Rust core, panics or unbounded resource consumption triggered by crafted archives or compressed streams, extraction path/symlink escapes, parser correctness issues with security impact, and unsafe-code issues in `omnizip-ffi`.

Out of scope: vulnerabilities in third-party command-line tools used only by benchmark harnesses, and feature requests or non-security bugs.
