# Security advisories, coordinated disclosure and CVE response

This document is the coordinated vulnerability disclosure (CVD) process and
advisory feed reference for the Omnizip project. It applies to every Omnizip
repository and release artifact and complements each repository's
`SECURITY.md`.

## Packages and advisory pages

Security advisories are published as **GitHub Security Advisories (GHSA)** in
the repository that owns the affected artifact. The public advisory list for
each repository is the authoritative feed:

| Repository | Artifacts | Advisory page |
|---|---|---|
| `omnizip/omnizip-rs` | `omnizip` crate (crates.io), `omnizip-ffi` cdylib release tarballs, `ozip` CLI release tarballs | <https://github.com/omnizip/omnizip-rs/security/advisories> |
| `omnizip/omnizip` | `omnizip` gem (ruby + precompiled platform gems) on RubyGems | <https://github.com/omnizip/omnizip/security/advisories> |
| `omnizip/omnizip-py` | `omnizip` wheels on PyPI | <https://github.com/omnizip/omnizip-py/security/advisories> |
| `omnizip/omnizip-ts` | `omnizip` npm/WebAssembly package | <https://github.com/omnizip/omnizip-ts/security/advisories> |

## Reporting a vulnerability

Use GitHub private vulnerability reporting on the affected repository:

- <https://github.com/omnizip/omnizip-rs/security/advisories/new>
- <https://github.com/omnizip/omnizip/security/advisories/new>
- <https://github.com/omnizip/omnizip-py/security/advisories/new>
- <https://github.com/omnizip/omnizip-ts/security/advisories/new>

Do **not** open a public issue for an unpatched vulnerability. Include the
affected package/version and runtime, a minimal reproducer or crafted input,
expected impact, and any suggested mitigation. If the defect is in the shared
Rust engine, report it against `omnizip-rs`; the bindings inherit the fix.

## CVD and CVE response runbook

These are best-effort targets for a small maintainer team; no bug bounty is
offered and no certification is implied.

1. **Acknowledge and triage** (target: within 3 business days). Acknowledge the
   report in the private GHSA advisory, reproduce it in a private fork or
   local branch, identify affected versions and ecosystems, and assess severity
   (CVSS, CWE). Keep the report private.
2. **Develop the fix** (target: initial assessment within 10 business days).
   Fix in a private branch, add a regression test or hostile-corpus input
   (`tests/security`, `tests/fuzz`), and prepare patch releases through the
   normal owner-triggered release workflows in each affected repository. Do
   not merge public pull requests containing exploit details before release.
3. **Coordinate across ecosystems** when the shared engine is affected:
   identify every affected artifact (crate, FFI tarballs, gem/platform gems,
   wheels, npm package), publish one GHSA per affected repository referencing
   the same root cause, and release patched versions in all affected
   registries.
4. **Publish the GHSA**. Complete the advisory in the affected repository's
   Security Advisories UI: affected products and version ranges, patched
   versions, CVSS, CWE, reporter credit (or anonymity), and release-note
   links. When a CVE identifier is warranted, request it through the
   **GitHub CNA** flow inside the same GHSA ("Request CVE"); GitHub assigns
   and publishes the CVE record as part of the advisory. No separate external
   CNA filing is required.
5. **Disclose and notify**. Publishing the GHSA makes it part of the GitHub
   Advisory Database and OSV feed. Link the advisory from the release notes
   and any affected repository README/SECURITY.md. Default coordinated
   disclosure is 90 days after report, or earlier when a fix is released and
   the reporter agrees; actively exploited critical issues are expedited.
6. **Follow up**. Confirm regression tests and fuzz coverage, verify the
   released artifacts' SBOMs and provenance
   (`scripts/verify_release_provenance.py`,
   `.github/workflows/verify-provenance.yml`), and update this runbook if the
   process exposed a gap.

### Boundaries

- Advisories are published only in Omnizip-owned repositories through GitHub
  Security Advisories. The project does not file issues, PRs or advisories
  against third-party repositories; if a defect is in a third-party dependency,
  the Omnizip advisory and release notes reference the upstream advisory
  instead.
- Do not post vulnerability details in public issues, discussions, chat or
  social media before the advisory is published.
- This runbook is not a legal, regulatory or certification commitment.

## Advisory feeds

Advisories are machine-readable from the GitHub Security Advisories
infrastructure once published; the project does not host a separate feed.

- **Repository advisory REST API** (public repositories, unauthenticated,
  rate-limited; set a `User-Agent`):

  ```bash
  curl -H 'Accept: application/vnd.github+json' \
    -H 'User-Agent: omnizip-advisory-feed' \
    https://api.github.com/repos/omnizip/omnizip-rs/security-advisories
  ```

  Use the same endpoint for `omnizip`, `omnizip-py` and `omnizip-ts`.

- **OSV.dev** (GitHub Advisory Database recopied into OSV): query by package
  with the ecosystem names `crates.io`, `PyPI`, `npm` and `RubyGems`:

  ```bash
  curl -X POST -H 'Content-Type: application/json' \
    -d '{"package":{"name":"omnizip","ecosystem":"crates.io"}}' \
    https://api.osv.dev/v1/query
  ```

- **GitHub Advisory Database API**:
  `https://api.github.com/advisories` with `ecosystem`/`affects` filters.

- **Release announcements**: each repository's Releases page has an Atom feed
  (`https://github.com/omnizip/<repo>/releases.atom`); security releases link
  their advisory.

As of 2027-01-01 no security advisories have been published; the advisory
endpoints return empty lists until the first GHSA is published.
