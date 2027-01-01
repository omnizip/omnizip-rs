# Security assurance

- **Disclosure and advisories**: see `SECURITY.md` and
  [`docs/security-advisories.md`](security-advisories.md) for the CVD/CVE
  response runbook, the GitHub Security Advisories feeds and the scope
  boundaries. Private vulnerability reporting is enabled on all four code
  repositories.
- **Security guarantees**: the engine crate is `#![forbid(unsafe_code)]`; the
  C ABI shim in `omnizip-ffi` is the documented unsafe boundary.
- **SBOMs**: every runtime publishes a CycloneDX 1.5 SBOM committed under
  `sbom/`, regenerated and validated by a repo-local `SBOM` workflow:

  | Repository | SBOM | Scope |
  |---|---|---|
  | `omnizip/omnizip-rs` | `sbom/omnizip-rs.cdx.json` | `omnizip` crate and all Rust workspace/lockfile components (generated from `Cargo.lock`) |
  | `omnizip/omnizip` | `sbom/omnizip.cdx.json` | `omnizip` gem: Ruby runtime dependency closure (gemspec + `Gemfile.lock`) and the native Rust extension/engine crates (`Cargo.lock`) |
  | `omnizip/omnizip-py` | `sbom/omnizip-py.cdx.json` | `omnizip` wheels: Python runtime dependencies (`pyproject.toml`) and the native PyO3/Rust engine crates (`Cargo.lock`) |
  | `omnizip/omnizip-ts` | `sbom/omnizip-ts.cdx.json` | `omnizip` npm package: npm runtime dependencies (none) and the Rust/WebAssembly engine crates (`Cargo.lock`) |

  Each repository carries the same `scripts/generate_sbom.py` pattern
  (stdlib-only Python) and `scripts/validate_sbom.py` (CycloneDX 1.5
  structural validation: required fields, component types, RFC 3339
  timestamp, unique `bom-ref`/purl, hash algorithm names, dependency
  references). The `SBOM` workflow regenerates, validates, checks the
  committed SBOM's root component and uploads the SBOM artifact on release
  tags, relevant pull requests and manual dispatch.
- **Provenance and attestations**: every registry release has a verifiable
  provenance mechanism:

  | Registry / artifact | Mechanism | How to verify |
  |---|---|---|
  | crates.io `omnizip` | crates.io Trusted Publishing (OIDC) via release-plz; no long-lived token | crates.io API version object `trustpub_data` (`provider: github`, `repository: omnizip/omnizip-rs`, `run_id`, `sha`) |
  | PyPI `omnizip` wheels | PyPI Trusted Publishing (OIDC) in `release.yml`; PEP 740 attestations generated automatically | PyPI Simple JSON API `provenance` URL on every wheel; `https://pypi.org/integrity/omnizip/<version>/<wheel>/provenance` (publisher `GitHub`, repository `omnizip/omnizip-py`, workflow `release.yml`) |
  | npm `omnizip` | npm Trusted Publishing (OIDC) + `npm publish --provenance` (SLSA v1) | npm registry `dist.attestations.url` / `https://registry.npmjs.org/-/npm/v1/attestations/omnizip@<version>`; `npm audit signatures` |
  | RubyGems `omnizip` gems | RubyGems Trusted Publishing (OIDC) + Sigstore attestation on push | `https://rubygems.org/api/v1/attestations/<full-name>.json` (e.g. `omnizip-0.4.65-x86_64-linux`); `gem push --attestation` |
  | GitHub release tarballs (`omnizip-ffi`, `ozip`) | `actions/attest-build-provenance@v2` + `SHA256SUMS` | `sha256sum -c SHA256SUMS` and `gh attestation verify <file> -R omnizip/omnizip-rs --signer-workflow omnizip/omnizip-rs/.github/workflows/<release-binary.yml|ozip-binaries.yml>` |

  `scripts/verify_release_provenance.py` checks the four registries against
  their public APIs and `.github/workflows/verify-provenance.yml` runs it on
  demand together with the release tarball checksum/attestation checks.

  RubyGems attestation detail: the `platform-publish` job in
  `omnizip/omnizip`'s `release.yml` installs RubyGems 4.1.4 and
  `sigstore-cli` 0.3.0, signs each platform gem with the GitHub Actions OIDC
  identity, and pushes with `gem push --attestation`. The plain `ruby`
  platform gem is pushed by the shared `metanorma/ci` release workflow;
  whether it carries a Sigstore attestation depends on that workflow's
  RubyGems version. `verify_release_provenance.py` reports the per-artifact
  attestation counts so any gap is visible.
- **OpenSSF Scorecard**: each repository has
  `.github/workflows/scorecard.yml` running the OpenSSF Scorecard analysis on
  pushes to `main`, a weekly schedule and branch-protection changes; SARIF is
  uploaded to GitHub code scanning and, for public repositories, published to
  the Scorecard API (`https://scorecard.dev/viewer/?uri=github.com/omnizip/<repo>`).
  Results appear after the workflow first runs on the default branch.
- **OSS-Fuzz**: staged onboarding files live in `oss-fuzz/` (`project.yaml`,
  `Dockerfile`, `build.sh`, `README.md`) for the 26 existing `cargo-fuzz`
  targets under `tests/fuzz`. OSS-Fuzz participation requires onboarding by
  the external `google/oss-fuzz` project (a pull request against that
  third-party repository); it has **not** been submitted and the project is
  **not** listed in OSS-Fuzz. The repository's own nightly fuzz workflow
  (`.github/workflows/fuzz.yml`) covers the same target set, and
  `scripts/validate_oss_fuzz.py` keeps the staged files, `tests/fuzz/Cargo.toml`
  and the workflow matrix in sync.
- **Fuzzing**: codec fuzz targets live under `tests/fuzz`; archive-parser and
  extraction-walker targets plus 2026 hostile-corpus regressions run through
  the scheduled fuzz workflow. Advisories, CVE response and feed details are
  in [`docs/security-advisories.md`](security-advisories.md).

## Local verification

```bash
# omnizip-rs
python3 scripts/validate_sbom.py --min-components 1 sbom/omnizip-rs.cdx.json
python3 scripts/validate_oss_fuzz.py
python3 scripts/verify_release_provenance.py --report-only

# each binding repository
python3 scripts/validate_sbom.py --min-components 1 sbom/<name>.cdx.json
```
