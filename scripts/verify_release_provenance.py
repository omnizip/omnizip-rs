#!/usr/bin/env python3
"""Verify release provenance/attestation coverage across Omnizip registries.

Queries the public registry APIs for the latest (or a given) release of the
``omnizip`` package and reports whether each registry shows the expected
provenance evidence:

  crates.io  trusted-publishing record (trustpub_data: GitHub repository/run/sha)
  PyPI       PEP 740 provenance URLs on every wheel + publisher identity
  npm        dist.attestations SLSA v1 provenance + attestation bundle
  RubyGems   Sigstore attestations for every platform gem and the ruby gem

Usage:
    python3 scripts/verify_release_provenance.py
    python3 scripts/verify_release_provenance.py --ecosystems crates,pypi,npm
    python3 scripts/verify_release_provenance.py --gem-version 0.4.65 --report report.json

GitHub release tarball attestations and SHA256SUMS are checked with the
``gh`` CLI in .github/workflows/verify-provenance.yml (they are not registry
metadata). Exit status is nonzero when any selected ecosystem check fails;
``--report-only`` always exits 0 after printing the report.
"""
from __future__ import annotations

import argparse
import json
import sys
import urllib.error
import urllib.request
from pathlib import Path

USER_AGENT = "omnizip-provenance-check/1 (+https://github.com/omnizip/omnizip-rs)"
TIMEOUT = 30


def fetch_json(url: str, headers: dict[str, str] | None = None) -> object:
    request_headers = {"User-Agent": USER_AGENT, "Accept": "application/json"}
    if headers:
        request_headers.update(headers)
    request = urllib.request.Request(url, headers=request_headers)
    with urllib.request.urlopen(request, timeout=TIMEOUT) as response:
        return json.load(response)


def check_result(
    ecosystem: str,
    package: str,
    version: str | None,
    checks: list[tuple[str, bool, str]],
) -> dict:
    return {
        "ecosystem": ecosystem,
        "package": package,
        "version": version,
        "ok": all(ok for _, ok, _ in checks) and bool(checks),
        "checks": [{"name": name, "ok": ok, "detail": detail} for name, ok, detail in checks],
    }


def check_crates(version: str | None) -> dict:
    version = version or ""
    try:
        if not version:
            info = fetch_json("https://crates.io/api/v1/crates/omnizip")
            version = info["crate"].get("max_stable_version") or info["crate"]["max_version"]
        data = fetch_json(f"https://crates.io/api/v1/crates/omnizip/{version}")
        trustpub = (data.get("version") or {}).get("trustpub_data")
        checks = [
            ("trustpub_data present", isinstance(trustpub, dict), "crates.io trusted-publishing record"),
            (
                "trustpub provider is github",
                isinstance(trustpub, dict) and trustpub.get("provider") == "github",
                f"provider={trustpub.get('provider') if isinstance(trustpub, dict) else None}",
            ),
            (
                "trustpub repository is omnizip/omnizip-rs",
                isinstance(trustpub, dict) and trustpub.get("repository") == "omnizip/omnizip-rs",
                f"repository={trustpub.get('repository') if isinstance(trustpub, dict) else None}",
            ),
            (
                "trustpub run and commit recorded",
                isinstance(trustpub, dict) and bool(trustpub.get("run_id")) and bool(trustpub.get("sha")),
                f"run_id={trustpub.get('run_id') if isinstance(trustpub, dict) else None} "
                f"sha={trustpub.get('sha') if isinstance(trustpub, dict) else None}",
            ),
        ]
    except Exception as exc:  # noqa: BLE001 - report every failure in the comparison
        checks = [("crates.io lookup", False, str(exc))]
    return check_result("crates.io", "omnizip", version or None, checks)


def check_pypi(version: str | None) -> dict:
    version = version or ""
    try:
        if not version:
            info = fetch_json("https://pypi.org/pypi/omnizip/json")
            version = info["info"]["version"]
        simple = fetch_json(
            "https://pypi.org/simple/omnizip/",
            headers={"Accept": "application/vnd.pypi.simple.v1+json"},
        )
        files = [
            entry
            for entry in simple.get("files", [])
            if entry.get("filename", "").startswith(f"omnizip-{version}-")
            or entry.get("filename") == f"omnizip-{version}.tar.gz"
        ]
        wheels = [entry for entry in files if entry.get("filename", "").endswith(".whl")]
        missing = [entry["filename"] for entry in files if not entry.get("provenance")]
        checks = [
            ("release files found", bool(files), f"{len(wheels)} wheels, {len(files)} files"),
            (
                "PEP 740 provenance URL on every file",
                bool(files) and not missing,
                f"missing on {len(missing)} files: {missing[:3]}" if missing else "all files have provenance URLs",
            ),
        ]
        provenance_url = next(
            (entry["provenance"] for entry in files if entry.get("provenance")), None
        )
        if provenance_url:
            provenance = fetch_json(provenance_url)
            bundles = provenance.get("attestation_bundles") or []
            publisher = (bundles[0].get("publisher") if bundles else None) or {}
            attestation_count = sum(len(bundle.get("attestations") or []) for bundle in bundles)
            checks.extend(
                [
                    (
                        "attestation bundles present",
                        bool(bundles) and attestation_count > 0,
                        f"{len(bundles)} bundle(s), {attestation_count} attestation(s)",
                    ),
                    (
                        "publisher is GitHub omnizip/omnizip-py",
                        publisher.get("kind") == "GitHub"
                        and publisher.get("repository") == "omnizip/omnizip-py",
                        f"kind={publisher.get('kind')} repository={publisher.get('repository')} "
                        f"workflow={publisher.get('workflow')}",
                    ),
                ]
            )
        else:
            checks.append(("provenance document", False, "no provenance URL to fetch"))
    except Exception as exc:  # noqa: BLE001
        checks = [("PyPI lookup", False, str(exc))]
    return check_result("PyPI", "omnizip", version or None, checks)


def check_npm(version: str | None) -> dict:
    version = version or ""
    try:
        if not version:
            packument = fetch_json("https://registry.npmjs.org/omnizip")
            version = packument["dist-tags"]["latest"]
        document = fetch_json(f"https://registry.npmjs.org/omnizip/{version}")
        attestations = (document.get("dist") or {}).get("attestations") or {}
        provenance = attestations.get("provenance") or {}
        checks = [
            (
                "dist.attestations present",
                bool(attestations),
                f"url={attestations.get('url')}",
            ),
            (
                "provenance predicate is SLSA v1",
                provenance.get("predicateType") == "https://slsa.dev/provenance/v1",
                f"predicateType={provenance.get('predicateType')}",
            ),
        ]
        attestation_url = attestations.get("url")
        if attestation_url:
            bundle = fetch_json(attestation_url)
            items = bundle.get("attestations") or []
            types = sorted({item.get("predicateType") for item in items if item.get("predicateType")})
            checks.append(
                (
                    "attestation bundle includes SLSA v1 provenance",
                    "https://slsa.dev/provenance/v1" in types,
                    f"predicateTypes={types}",
                )
            )
        else:
            checks.append(("attestation bundle", False, "no attestations URL"))
    except Exception as exc:  # noqa: BLE001
        checks = [("npm lookup", False, str(exc))]
    return check_result("npm", "omnizip", version or None, checks)


def check_rubygems(version: str | None) -> dict:
    version = version or ""
    try:
        versions = fetch_json("https://rubygems.org/api/v1/versions/omnizip.json")
        if not version:
            version = versions[0]["number"]
        platforms = sorted(
            entry.get("platform") or "ruby"
            for entry in versions
            if entry.get("number") == version
        )
        full_names = [
            f"omnizip-{version}" if platform == "ruby" else f"omnizip-{version}-{platform}"
            for platform in platforms
        ]
        attested, missing = [], []
        for full_name in full_names:
            try:
                attestations = fetch_json(
                    f"https://rubygems.org/api/v1/attestations/{full_name}.json"
                )
            except urllib.error.HTTPError as exc:
                if exc.code == 404:
                    attestations = []
                else:
                    raise
            if isinstance(attestations, list) and attestations:
                attested.append(full_name)
            else:
                missing.append(full_name)
        checks = [
            ("release artifacts found", bool(full_names), f"{len(full_names)} gem artifacts"),
            (
                "Sigstore attestation on every gem artifact",
                bool(full_names) and not missing,
                f"{len(attested)}/{len(full_names)} attested"
                + (f"; missing: {missing[:4]}" if missing else ""),
            ),
        ]
    except Exception as exc:  # noqa: BLE001
        checks = [("RubyGems lookup", False, str(exc))]
    return check_result("RubyGems", "omnizip", version or None, checks)


CHECKERS = {
    "crates": check_crates,
    "pypi": check_pypi,
    "npm": check_npm,
    "rubygems": check_rubygems,
}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--crates-version", default=None)
    parser.add_argument("--pypi-version", default=None)
    parser.add_argument("--npm-version", default=None)
    parser.add_argument("--gem-version", default=None)
    parser.add_argument(
        "--ecosystems",
        default="crates,pypi,npm,rubygems",
        help="comma-separated list of ecosystems to check",
    )
    parser.add_argument("--report", default=None, help="write the JSON report to this path")
    parser.add_argument(
        "--report-only",
        action="store_true",
        help="always exit 0 after printing the report",
    )
    args = parser.parse_args(argv)

    requested = [item.strip() for item in args.ecosystems.split(",") if item.strip()]
    unknown = [item for item in requested if item not in CHECKERS]
    if unknown:
        parser.error(f"unknown ecosystem(s): {', '.join(unknown)}")

    versions = {
        "crates": args.crates_version,
        "pypi": args.pypi_version,
        "npm": args.npm_version,
        "rubygems": args.gem_version,
    }
    reports = [CHECKERS[name](versions[name]) for name in requested]

    summary = {"ok": all(report["ok"] for report in reports), "reports": reports}
    for report in reports:
        version = report["version"] or "latest"
        status = "PASS" if report["ok"] else "FAIL"
        print(f"{status} {report['ecosystem']} {report['package']}@{version}")
        for check in report["checks"]:
            mark = "ok" if check["ok"] else "FAIL"
            print(f"  [{mark}] {check['name']}: {check['detail']}")

    if args.report:
        path = Path(args.report)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        print(f"wrote {path}")

    if args.report_only:
        return 0
    return 0 if summary["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
