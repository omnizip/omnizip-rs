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
# LimniFS still names the old per-module crates (omnizip-lzma, ...) and
# imports them as omnizip_lzma::. Point every manifest at the workspace's
# single omnizip crate and rewrite those module imports in its sources;
# the clone stays disposable, nothing is pushed back. Downstream is
# mid-migration, so a manifest may name both the per-module crates and
# the consolidated `omnizip` crate (a multi-line entry): every omnizip
# dependency entry is dropped and replaced by one path dependency, and
# feature-array `dep:omnizip` / `dep:omnizip-*` entries are removed.
python3 - "$CLONE" "$WORKSPACE" <<'PY'
import os, re, sys

clone, workspace = sys.argv[1], sys.argv[2]
modules = {
    "archive_core", "blosc", "brotli", "bzip2", "checksum", "codecs",
    "cpio", "crypto", "deflate", "deflate64", "filters", "flac", "fsst",
    "glza", "iso", "libdeflate", "lz4", "lzma", "ole", "par2", "ppmd",
    "rar", "ricepp", "rpm", "sevenzip", "snappy", "tar", "xar", "zip",
    "zpaq", "zstd",
}
path = os.path.join(workspace, "omnizip").replace('"', '\\"')
pat = re.compile(r"\bomnizip_(" + "|".join(sorted(modules)) + r")::")
# A dependency entry for either the consolidated crate or any per-module
# crate (inline tables can span lines, e.g. `features = [\n ... ]`).
dep = re.compile(r"^omnizip(?:-[a-z0-9-]+)?\s*=")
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


for root, dirs, files in os.walk(clone):
    dirs[:] = [d for d in dirs if d != ".git" and d != "target"]
    for name in files:
        p = os.path.join(root, name)
        if name == "Cargo.toml":
            with open(p) as f:
                lines = f.read().splitlines(True)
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
        elif name.endswith(".rs"):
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
