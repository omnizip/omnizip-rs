# Contributing to Omnizip

Thank you for improving Omnizip. The project values correctness, deterministic
output, memory safety and reviewable changes over speed of contribution.

## Before you start

- Open or find an issue for non-trivial changes and describe the problem and
  proposed behaviour.
- Read the repository's `CLAUDE.md` and relevant architecture/spec notes.
- Use the existing test harnesses: unit/integration tests, differential
  fixtures, determinism vectors, fuzz-smoke/property tests and format fixtures.

## Pull requests

- Work on a branch and open a pull request; never push directly to `main`.
- Keep commits focused; reference the issue with `Fixes #N` where appropriate.
- Run formatting and tests for the affected crates/packages (`cargo fmt --all
  -- --check`, targeted `cargo test`/`cargo clippy`; `bundle exec rake` for
  Ruby; `python -m unittest`/cargo tests for Python; `cargo test --workspace`
  and smoke tests for TypeScript).
- Do not weaken safety invariants (`#![forbid(unsafe_code)]` in library
  crates), determinism, or existing format compatibility without an explicit
  design discussion.
- Do not add C library dependencies or platform requirements without owner
  approval.
- Follow the privacy/security guidance in `SECURITY.md`; never open a public
  issue for an unpatched vulnerability.

## License

By contributing, you agree that your contributions are licensed under the
repository's license (MIT OR Apache-2.0 for Rust/Python/TypeScript; MIT for
the Ruby gem where applicable).
