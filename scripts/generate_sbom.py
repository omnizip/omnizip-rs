#!/usr/bin/env python3
"""Generate a CycloneDX 1.5 SBOM from a Cargo.lock file (stdlib only).

Usage:
    python3 scripts/generate_sbom.py \
        --lockfile Cargo.lock --output sbom/omnizip-rs.cdx.json
    python3 scripts/generate_sbom.py \
        --lockfile Cargo.lock --output /tmp/omnizip-rs.cdx.json \
        --check sbom/omnizip-rs.cdx.json

``--check`` validates a committed SBOM's CycloneDX structure and confirms its
root component (name, version, purl) matches the SBOM generated from the
current manifests. ``--strict-check`` additionally requires the exact same
component purl set (appropriate only when the lockfile is committed).
"""
from __future__ import annotations

import argparse
import datetime
import json
import os
import re
import sys
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from validate_sbom import validate as validate_sbom  # noqa: E402


def parse_lock(text: str) -> list[dict[str, str]]:
    packages: list[dict[str, str]] = []
    current: dict[str, str] | None = None
    for line in text.splitlines():
        line = line.strip()
        if line == "[[package]]":
            if current:
                packages.append(current)
            current = {}
        elif current is not None and " = " in line:
            key, value = line.split(" = ", 1)
            if key in ("name", "version", "source", "checksum"):
                current[key] = value.strip('"')
    if current:
        packages.append(current)
    return packages


def timestamp() -> str:
    epoch = os.environ.get("SOURCE_DATE_EPOCH")
    if epoch:
        moment = datetime.datetime.fromtimestamp(int(epoch), datetime.timezone.utc)
    else:
        moment = datetime.datetime.now(datetime.timezone.utc)
    return moment.replace(microsecond=0).isoformat().replace("+00:00", "Z")


def build_sbom(args: argparse.Namespace) -> dict:
    lock = Path(args.lockfile)
    if not lock.exists():
        raise SystemExit(f"missing {lock}")
    packages = parse_lock(lock.read_text(encoding="utf-8"))

    root_version = args.root_version
    if not root_version:
        cargo = Path("Cargo.toml")
        if cargo.exists():
            match = re.search(
                r'\[workspace\.package\][\s\S]*?version\s*=\s*"([^"]+)"',
                cargo.read_text(encoding="utf-8"),
            )
            if match:
                root_version = match.group(1)
    root_version = root_version or "0.0.0"
    root_purl = f"pkg:cargo/{args.root_name}@{root_version}"

    components = []
    seen: set[str] = set()
    for pkg in sorted(
        packages, key=lambda p: (p.get("name", ""), p.get("version", ""))
    ):
        name = pkg.get("name")
        version = pkg.get("version")
        if not name or not version:
            continue
        purl = f"pkg:cargo/{name}@{version}"
        if purl == root_purl:
            # metadata.component describes the crate itself; repeating it in
            # components would duplicate the bom-ref.
            continue
        if purl in seen:
            continue
        seen.add(purl)
        components.append(
            {
                "type": "library",
                "bom-ref": purl,
                "name": name,
                "version": version,
                "purl": purl,
            }
        )

    seed = f"{args.root_name}@{root_version}:" + ",".join(
        component["bom-ref"] for component in components
    )
    serial = uuid.uuid5(uuid.NAMESPACE_URL, seed)
    return {
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "serialNumber": f"urn:uuid:{serial}",
        "version": 1,
        "metadata": {
            "timestamp": timestamp(),
            "tools": [
                {
                    "vendor": "Omnizip",
                    "name": "scripts/generate_sbom.py",
                    "version": "1",
                }
            ],
            "component": {
                "type": "application",
                "bom-ref": root_purl,
                "name": args.root_name,
                "version": root_version,
                "purl": root_purl,
            },
        },
        "components": components,
    }


def check_committed(path: Path, expected: dict, strict: bool) -> list[str]:
    errors: list[str] = []
    try:
        committed = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        return [f"cannot read committed SBOM {path}: {exc}"]
    for error in validate_sbom(committed):
        errors.append(f"committed SBOM: {error}")
    if not isinstance(committed, dict):
        return errors
    want_root = expected["metadata"]["component"]
    got_root = (committed.get("metadata") or {}).get("component") or {}
    for key in ("name", "version", "purl", "bom-ref"):
        if got_root.get(key) != want_root.get(key):
            errors.append(
                f"committed root component {key} is {got_root.get(key)!r}, "
                f"expected {want_root.get(key)!r} (regenerate the SBOM)"
            )
    want_purls = {component["purl"] for component in expected["components"]}
    got_purls = {
        component.get("purl")
        for component in committed.get("components", [])
        if isinstance(component, dict)
    }
    if strict and want_purls != got_purls:
        missing = sorted(want_purls - got_purls)
        extra = sorted(got_purls - want_purls)
        if missing:
            errors.append(f"committed SBOM is missing components: {missing[:10]}")
        if extra:
            errors.append(f"committed SBOM has stale components: {extra[:10]}")
    elif not strict:
        required = {component["name"] for component in expected["components"]}
        if required and not got_purls:
            errors.append("committed SBOM lists no components")
    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--lockfile", default="Cargo.lock")
    parser.add_argument("--output", default="sbom/omnizip-rs.cdx.json")
    parser.add_argument("--root-name", default="omnizip")
    parser.add_argument("--root-version", default=None)
    parser.add_argument(
        "--check",
        default=None,
        help="validate and compare this committed SBOM against the current lockfile",
    )
    parser.add_argument(
        "--strict-check",
        action="store_true",
        help="with --check, also require the exact same component purl set",
    )
    args = parser.parse_args(argv)

    sbom = build_sbom(args)
    errors = validate_sbom(sbom)
    if errors:
        for error in errors:
            print(f"generated SBOM invalid: {error}", file=sys.stderr)
        return 1

    if args.check:
        failures = check_committed(Path(args.check), sbom, args.strict_check)
        if failures:
            for failure in failures:
                print(f"check failed: {failure}", file=sys.stderr)
            return 1
        print(f"checked committed SBOM: {args.check}")

    out = Path(args.output)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(sbom, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"wrote {out} ({len(sbom['components'])} components)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
