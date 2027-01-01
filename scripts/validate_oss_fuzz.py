#!/usr/bin/env python3
"""Validate the staged OSS-Fuzz project files against the fuzz workspace.

Checks:
  * oss-fuzz/project.yaml has the required OSS-Fuzz keys for a Rust project;
  * oss-fuzz/Dockerfile uses the OSS-Fuzz Rust builder image, clones
    omnizip-rs and installs build.sh;
  * oss-fuzz/build.sh builds the tests/fuzz workspace and copies every target
    into $OUT;
  * every [[bin]] target in tests/fuzz/Cargo.toml has a matching
    tests/fuzz/targets/*.rs source (and no stray target sources exist);
  * the supported targets match the nightly fuzz workflow matrix.

Requires PyYAML (pip install pyyaml). Exits nonzero on any violation.
"""
from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

try:
    import yaml
except ImportError:  # pragma: no cover - environment problem
    print("PyYAML is required: pip install pyyaml", file=sys.stderr)
    raise SystemExit(2)

REQUIRED_PROJECT_KEYS = ("homepage", "main_repo", "language", "primary_contact")


def parse_bins(cargo_toml_text: str) -> list[tuple[str, str | None]]:
    bins: list[tuple[str, str | None]] = []
    in_bin = False
    name: str | None = None
    path: str | None = None

    def flush() -> None:
        nonlocal name, path
        if name:
            bins.append((name, path))
        name, path = None, None

    for raw in cargo_toml_text.splitlines():
        line = raw.strip()
        if line.startswith("[[bin]]"):
            flush()
            in_bin = True
            continue
        if in_bin and line.startswith("["):
            flush()
            in_bin = False
            continue
        if not in_bin:
            continue
        match = re.match(r'name\s*=\s*"([^"]+)"', line)
        if match:
            name = match.group(1)
        match = re.match(r'path\s*=\s*"([^"]+)"', line)
        if match:
            path = match.group(1)
    flush()
    return bins


def validate(root: Path) -> tuple[list[str], int]:
    errors: list[str] = []
    oss = root / "oss-fuzz"
    cargo_toml = root / "tests" / "fuzz" / "Cargo.toml"
    targets_dir = root / "tests" / "fuzz" / "targets"

    project_path = oss / "project.yaml"
    if not project_path.exists():
        errors.append("oss-fuzz/project.yaml is missing")
    else:
        project = yaml.safe_load(project_path.read_text(encoding="utf-8"))
        if not isinstance(project, dict):
            errors.append("oss-fuzz/project.yaml must be a mapping")
        else:
            for key in REQUIRED_PROJECT_KEYS:
                if not project.get(key):
                    errors.append(f"oss-fuzz/project.yaml is missing {key}")
            if project.get("language") != "rust":
                errors.append("oss-fuzz/project.yaml language must be rust")
            if project.get("fuzzing_engines") != ["libfuzzer"]:
                errors.append("oss-fuzz/project.yaml fuzzing_engines must be [libfuzzer]")
            if project.get("sanitizers") != ["address"]:
                errors.append("oss-fuzz/project.yaml sanitizers must be [address]")
            contact = str(project.get("primary_contact", ""))
            if "@" not in contact:
                errors.append("oss-fuzz/project.yaml primary_contact must be an email")
            for key in ("homepage", "main_repo"):
                if "github.com/omnizip/omnizip-rs" not in str(project.get(key, "")):
                    errors.append(f"oss-fuzz/project.yaml {key} must point to omnizip-rs")

    dockerfile_path = oss / "Dockerfile"
    if not dockerfile_path.exists():
        errors.append("oss-fuzz/Dockerfile is missing")
    else:
        dockerfile = dockerfile_path.read_text(encoding="utf-8")
        if not re.search(
            r"^FROM\s+gcr\.io/oss-fuzz-base/base-builder-rust:ubuntu-24-04\s*$",
            dockerfile,
            re.MULTILINE,
        ):
            errors.append("oss-fuzz/Dockerfile must use base-builder-rust:ubuntu-24-04")
        if "git clone" not in dockerfile or "github.com/omnizip/omnizip-rs" not in dockerfile:
            errors.append("oss-fuzz/Dockerfile must clone omnizip/omnizip-rs")
        if "COPY build.sh $SRC/" not in dockerfile:
            errors.append("oss-fuzz/Dockerfile must COPY build.sh $SRC/")

    build_sh_path = oss / "build.sh"
    if not build_sh_path.exists():
        errors.append("oss-fuzz/build.sh is missing")
    else:
        build_sh = build_sh_path.read_text(encoding="utf-8")
        if "cargo fuzz build -O --fuzz-dir tests/fuzz" not in build_sh:
            errors.append(
                "oss-fuzz/build.sh must run cargo fuzz build -O --fuzz-dir tests/fuzz"
            )
        if "tests/fuzz/target/x86_64-unknown-linux-gnu/release" not in build_sh:
            errors.append("oss-fuzz/build.sh must copy binaries from the cargo-fuzz target dir")
        if "tests/fuzz/targets/*.rs" not in build_sh:
            errors.append("oss-fuzz/build.sh must iterate tests/fuzz/targets/*.rs")
        if '"support"' not in build_sh:
            errors.append("oss-fuzz/build.sh must skip the shared support.rs helper")
        if "$OUT/" not in build_sh:
            errors.append("oss-fuzz/build.sh must copy targets into $OUT/")

    if not cargo_toml.exists():
        errors.append("tests/fuzz/Cargo.toml is missing")
        return errors, 0
    bins = parse_bins(cargo_toml.read_text(encoding="utf-8"))
    bin_names = [name for name, _ in bins]
    if len(bin_names) != len(set(bin_names)):
        errors.append("tests/fuzz/Cargo.toml has duplicate [[bin]] names")
    for name, path in bins:
        if not path:
            errors.append(f"tests/fuzz/Cargo.toml [[bin]] {name} has no path")
            continue
        if not path.startswith("targets/") or not path.endswith(".rs"):
            errors.append(f"tests/fuzz/Cargo.toml [[bin]] {name} path {path!r} is unexpected")
        if not (root / "tests" / "fuzz" / path).exists():
            errors.append(f"fuzz target source missing for {name}: tests/fuzz/{path}")

    source_targets = {
        path.stem for path in targets_dir.glob("*.rs") if path.name != "support.rs"
    } if targets_dir.exists() else set()
    bin_set = set(bin_names)
    if bin_set != source_targets:
        missing = sorted(source_targets - bin_set)
        extra = sorted(bin_set - source_targets)
        if missing:
            errors.append(f"targets missing from tests/fuzz/Cargo.toml: {missing}")
        if extra:
            errors.append(f"[[bin]] targets without a targets/*.rs source: {extra}")

    fuzz_workflow = root / ".github" / "workflows" / "fuzz.yml"
    if fuzz_workflow.exists():
        workflow = yaml.safe_load(fuzz_workflow.read_text(encoding="utf-8"))
        try:
            matrix = workflow["jobs"]["libfuzzer"]["strategy"]["matrix"]["target"]
        except (KeyError, TypeError):
            errors.append("fuzz.yml has no jobs.libfuzzer.strategy.matrix.target list")
        else:
            if set(matrix) != bin_set:
                missing = sorted(bin_set - set(matrix))
                extra = sorted(set(matrix) - bin_set)
                if missing:
                    errors.append(f"fuzz.yml matrix is missing targets: {missing}")
                if extra:
                    errors.append(f"fuzz.yml matrix lists unknown targets: {extra}")

    return errors, len(bin_names)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--root",
        default=str(Path(__file__).resolve().parent.parent),
        help="repository root (default: parent of scripts/)",
    )
    args = parser.parse_args(argv)
    errors, count = validate(Path(args.root))
    if errors:
        for error in errors:
            print(f"INVALID: {error}", file=sys.stderr)
        return 1
    print(f"valid staged OSS-Fuzz project files ({count} fuzz targets in sync)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
