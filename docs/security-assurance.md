# Security assurance

- **Disclosure**: see `SECURITY.md`; private vulnerability reporting is enabled
  on the repository.
- **Security guarantees**: the engine crate is `#![forbid(unsafe_code)]`; the
  C ABI shim in `omnizip-ffi` is the documented unsafe boundary.
- **SBOM**: `sbom/omnizip-rs.cdx.json` is a CycloneDX 1.5 component inventory
  generated from `Cargo.lock` by `scripts/generate_sbom.py`. The `SBOM`
  workflow regenerates it on tags, releases and lockfile changes and uploads
  it as an artifact.
- **Provenance**: crates.io, PyPI, RubyGems and npm releases use trusted
  publishing/OIDC; `release-binary.yml` attaches GitHub build-provenance
  attestations to the `omnizip-ffi` release tarballs and publishes SHA256SUMS.
- **Fuzzing**: codec fuzz targets live under `tests/fuzz`; archive-parser and
  extraction-walker targets plus 2026 hostile-corpus regressions are tracked in
  #987 and run through the scheduled fuzz workflow.
- **SBOM scope**: the generated SBOM lists Rust dependency components from
  `Cargo.lock`; bindings use the same engine lockfile and inherit the same
  component inventory.
