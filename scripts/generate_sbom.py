#!/usr/bin/env python3
"""Generate a CycloneDX 1.5 SBOM from a Cargo.lock file (stdlib only)."""
import argparse
import datetime
import json
import os
import re
import sys
import uuid
from pathlib import Path


def parse_lock(text: str):
    packages = []
    current = None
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


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--lockfile", default="Cargo.lock")
    parser.add_argument("--output", default="sbom/omnizip-rs.cdx.json")
    parser.add_argument("--root-name", default="omnizip")
    parser.add_argument("--root-version", default=None)
    args = parser.parse_args()

    lock = Path(args.lockfile)
    if not lock.exists():
        print(f"missing {lock}", file=sys.stderr)
        return 1
    packages = parse_lock(lock.read_text())
    root_version = args.root_version
    if not root_version:
        cargo = Path("Cargo.toml")
        if cargo.exists():
            m = re.search(r'\[workspace\.package\][\s\S]*?version\s*=\s*"([^"]+)"', cargo.read_text())
            if m:
                root_version = m.group(1)
    root_version = root_version or "0.0.0"

    components = []
    seen = set()
    for pkg in sorted(packages, key=lambda p: (p.get("name", ""), p.get("version", ""))):
        name = pkg.get("name")
        version = pkg.get("version")
        if not name or not version:
            continue
        key = f"{name}@{version}"
        if key in seen:
            continue
        seen.add(key)
        components.append({
            "type": "library",
            "bom-ref": f"pkg:cargo/{name}@{version}",
            "name": name,
            "version": version,
            "purl": f"pkg:cargo/{name}@{version}",
        })

    epoch = os.environ.get("SOURCE_DATE_EPOCH")
    if epoch:
        ts = datetime.datetime.fromtimestamp(int(epoch), datetime.timezone.utc)
    else:
        ts = datetime.datetime.now(datetime.timezone.utc)
    seed = f"{args.root_name}@{root_version}:" + ",".join(c["bom-ref"] for c in components)
    serial = uuid.uuid5(uuid.NAMESPACE_URL, seed)
    sbom = {
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "serialNumber": f"urn:uuid:{serial}",
        "version": 1,
        "metadata": {
            "timestamp": ts.replace(microsecond=0).isoformat().replace("+00:00", "Z"),
            "tools": [{"vendor": "Omnizip", "name": "scripts/generate_sbom.py", "version": "1"}],
            "component": {
                "type": "application",
                "bom-ref": f"pkg:cargo/{args.root_name}@{root_version}",
                "name": args.root_name,
                "version": root_version,
                "purl": f"pkg:cargo/{args.root_name}@{root_version}",
            },
        },
        "components": components,
    }
    out = Path(args.output)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(sbom, indent=2, sort_keys=True) + "\n")
    print(f"wrote {out} ({len(components)} components)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
