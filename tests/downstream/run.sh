#!/usr/bin/env bash
# Downstream conformance gate: run the LimniFS test suite against the
# CURRENT omnizip-rs workspace.
#
# Why this exists: every LimniFS validation pass has caught omnizip
# regressions our own suites missed (#388 MATCH_LEN_CAP CI hang, #408
# the uncapped-default repeat). Their whole-file drop tests exercise
# content classes and timing envelopes our unit tests don't. This
# harness makes their suite OUR gate: a clone at the pinned ref, with
# every omnizip-* dependency patched to this workspace, runs the full
# LimniFS test suite. If it fails here, it fails before shipping.
#
# Usage: tests/downstream/run.sh [workspace-dir]
#   workspace-dir defaults to the repo root this script lives in.
#
# The pin lives in limnifs-ref.txt (same convention as the Ruby
# differential harness). Bump it deliberately: a new pin should come
# with a note about what changed downstream.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
WORKSPACE="${1:-$ROOT}"
# LIMNIFS_REF overrides the pin (the canary runs against main).
REF="${LIMNIFS_REF:-$(cat "$ROOT/tests/downstream/limnifs-ref.txt")}"
REPO="https://github.com/limnifs/limnifs.git"
CLONE="${CLONE_DIR:-$(mktemp -d "${TMPDIR:-/tmp}/omnizip-downstream-XXXXXX")}"

echo "==> cloning limnifs @ $REF into $CLONE"
git clone --quiet "$REPO" "$CLONE"
git -C "$CLONE" checkout --quiet "$REF"

echo "==> adapting LimniFS to the single omnizip crate ($WORKSPACE/omnizip)"
# A manifest using the consolidated `omnizip` crate gets that entry
# redirected to the workspace path, preserving its features and keeping
# any separately pinned per-module crates (omnizip-brotli/omnizip-lz4
# frozen for the v1 format) and their imports intact. A manifest that
# still only names the old per-module crates (omnizip-lzma, ...) has
# every omnizip dependency entry replaced by one path dependency, its
# dep:omnizip* feature references removed, and its omnizip_*:: imports
# rewritten to the consolidated crate. The clone stays disposable,
# nothing is pushed back.
python3 - "$CLONE" "$WORKSPACE" <<'PY'
import os, re, sys

clone, workspace = sys.argv[1], sys.argv[2]
modules = {
    "archive_core", "blosc", "brotli", "bzip2", "bzip3", "checksum", "codecs",
    "cpio", "crypto", "deflate", "deflate64", "filters", "flac", "fsst",
    "glza", "iso", "libdeflate", "lz4", "lzma", "ole", "par2", "ppmd",
    "rar", "ricepp", "rpm", "sevenzip", "snappy", "tar", "xar", "zip",
    "zpaq", "zstd",
}
path = os.path.join(workspace, "omnizip").replace('"', '\\"')
pat = re.compile(r"\bomnizip_(" + "|".join(sorted(modules)) + r")::")
# A dependency entry for any omnizip crate (inline tables can span
# lines, e.g. `features = [\n ... ]`).
dep = re.compile(r"^omnizip(?:-[a-z0-9-]+)?\s*=")
# The consolidated crate entry (no `-module` suffix).
unified_dep = re.compile(r"^omnizip\s*=")
dep_ref_head = re.compile(r'"dep:omnizip(?:-[a-z0-9-]+)?"\s*,\s*')
dep_ref_tail = re.compile(r',\s*"dep:omnizip(?:-[a-z0-9-]+)?"')
dep_ref_only = re.compile(r'"dep:omnizip(?:-[a-z0-9-]+)?"')
dep_ref_slash = re.compile(r'"omnizip-[a-z0-9-]+/')


def entry_end(lines, start):
    """Return the index of the last line of the `key = value` entry."""
    depth = 0
    in_str = False
    i = start
    while i < len(lines):
        line = lines[i]
        j = 0
        while j < len(line):
            ch = line[j]
            if in_str:
                if ch == "\\":
                    j += 2
                    continue
                if ch == '"':
                    in_str = False
            elif ch == '"':
                in_str = True
            elif ch in "{[":
                depth += 1
            elif ch in "}]":
                depth -= 1
            elif ch == "#":
                break
            j += 1
        if depth <= 0 and not in_str:
            return i
        i += 1
    return len(lines) - 1


def drop_dep_refs(line):
    """Feature arrays no longer name per-module optional deps."""
    while True:
        before = line
        line = dep_ref_head.sub("", line)
        line = dep_ref_tail.sub("", line)
        line = dep_ref_only.sub("", line)
        line = dep_ref_slash.sub('"omnizip/', line)
        if line == before:
            return line


def redirect_unified_entry(entry):
    """Point an existing unified omnizip entry at the workspace path.

    Everything else in the entry (default-features, features, optional)
    stays as written, so feature resolution matches the real manifest.
    A version requirement is replaced by the path (not kept beside it):
    a path dependency's version field must match the workspace version,
    and a downstream pin from an older major line must not block the
    against-this-workspace gate after a major release.
    """
    if any(re.search(r"\bpath\s*=", line) for line in entry):
        return entry
    if any(re.search(r'\bversion\s*=\s*"[^"]*"', line) for line in entry):
        return [
            re.sub(r'\bversion\s*=\s*"[^"]*"', f'path = "{path}"', line)
            for line in entry
        ]
    first = entry[0]
    brace = first.find("{")
    if brace != -1:
        before, after = first[: brace + 1], first[brace + 1 :]
        if re.fullmatch(r"\s*\}", after):
            entry[0] = f'{before} path = "{path}" }}'
        else:
            entry[0] = before + f' path = "{path}",' + after
        return entry
    return [
        re.sub(r'version\s*=\s*"[^"]*"', f'path = "{path}"', line)
        for line in entry
    ]


def adapt_manifest(p):
    """Redirect the unified omnizip dep; return True for that layout."""
    with open(p) as f:
        lines = f.read().splitlines(True)
    if any(unified_dep.match(line) for line in lines):
        out, i = [], 0
        while i < len(lines):
            if unified_dep.match(lines[i]):
                last = entry_end(lines, i)
                out.extend(redirect_unified_entry(lines[i : last + 1]))
                i = last + 1
                continue
            out.append(lines[i])
            i += 1
        with open(p, "w") as f:
            f.write("".join(out))
        return True
    out, added, i = [], False, 0
    while i < len(lines):
        if dep.match(lines[i]):
            last = entry_end(lines, i)
            if not added:
                out.append(f'omnizip = {{ path = "{path}" }}\n')
                added = True
            i = last + 1
            continue
        out.append(drop_dep_refs(lines[i]))
        i += 1
    if added:
        with open(p, "w") as f:
            f.write("".join(out))
    return False


manifest_new = {}
for root, dirs, files in os.walk(clone):
    dirs[:] = [d for d in dirs if d != ".git" and d != "target"]
    if "Cargo.toml" in files:
        p = os.path.abspath(os.path.join(root, "Cargo.toml"))
        manifest_new[p] = adapt_manifest(p)


def package_is_unified(p):
    """True when the nearest enclosing manifest uses the unified crate."""
    d = os.path.dirname(os.path.abspath(p))
    root = os.path.abspath(clone)
    while True:
        mp = os.path.join(d, "Cargo.toml")
        if mp in manifest_new:
            return manifest_new[mp]
        if d == root or os.path.dirname(d) == d:
            return False
        d = os.path.dirname(d)


for root, dirs, files in os.walk(clone):
    dirs[:] = [d for d in dirs if d != ".git" and d != "target"]
    for name in files:
        if not name.endswith(".rs"):
            continue
        p = os.path.join(root, name)
        # Unified-layout packages keep their omnizip_* imports against
        # the separately pinned per-module crates (e.g. frozen brotli/lz4).
        if package_is_unified(p):
            continue
        with open(p) as f:
            src = f.read()
        dst = pat.sub(lambda m: "omnizip::" + m.group(1) + "::", src)
        if dst != src:
            with open(p, "w") as f:
                f.write(dst)
PY

echo "==> running the LimniFS suite (release, full workspace)"
cd "$CLONE"
# Their slowest suites take ~4 minutes each; the CI job's timeout
# bounds the pathological-hang class this gate exists to catch.
cargo test --release --workspace

echo "==> downstream gate PASSED at limnifs@$REF"
