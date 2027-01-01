# OSS-Fuzz integration (staged, not yet onboarded)

This directory holds the project files needed to onboard `omnizip` into
[OSS-Fuzz](https://github.com/google/oss-fuzz):

| File | Target path in `google/oss-fuzz` |
|---|---|
| `project.yaml` | `projects/omnizip/project.yaml` |
| `Dockerfile` | `projects/omnizip/Dockerfile` |
| `build.sh` | `projects/omnizip/build.sh` |

## Status: staged only — external onboarding required

OSS-Fuzz is a Google-run, third-party project. Adding a project means opening
a pull request against `google/oss-fuzz`; that is an external submission and
is **not** done automatically or unilaterally from this repository. As of
2027-01-01 these files are staged here and the project is **not** listed in
OSS-Fuzz. The maintainer team decides whether and when to submit them.

Until onboarding is accepted, continuous fuzzing runs in this repository via
`.github/workflows/fuzz.yml` (nightly `cargo fuzz` over every target in
`tests/fuzz/Cargo.toml`, covering codecs, archive containers, legacy formats,
and the extraction walker).

## What would be submitted

- `project.yaml` declares the Rust project, the `libfuzzer` engine, the
  `address` sanitizer, and the maintainer contact (confirm the address before
  submission).
- `Dockerfile` builds from `gcr.io/oss-fuzz-base/base-builder-rust:ubuntu-24-04`
  and clones `https://github.com/omnizip/omnizip-rs`.
- `build.sh` runs `cargo fuzz build -O --fuzz-dir tests/fuzz` (the fuzz
  workspace lives under `tests/fuzz/`, not the default top-level `fuzz/`) and
  copies every target in `tests/fuzz/targets/*.rs` (except the shared
  `support.rs` helper) to `$OUT`.

## Verification before submission

`scripts/validate_oss_fuzz.py` checks that these files stay in sync with the
fuzz workspace: `project.yaml` has the required OSS-Fuzz keys, the Dockerfile
uses the Rust builder image and clones the repository, and every `[[bin]]`
target in `tests/fuzz/Cargo.toml` has a matching `tests/fuzz/targets/*.rs`
source (and vice versa). Run:

```bash
python3 scripts/validate_oss_fuzz.py
```

## Not in this staged set

- Seed corpora: no corpus archive is committed (corpora are generated or
  fetched by tests); OSS-Fuzz starts from empty corpora until a seed corpus
  is added.
- `.options` files: per-target libFuzzer options can be added later if a
  target needs a specific `max_len` or timeout.
