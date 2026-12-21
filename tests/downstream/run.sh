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
# the clone stays disposable, nothing is pushed back.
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
dep = re.compile(r"^omnizip-[a-z0-9-]+\s*=")

for root, dirs, files in os.walk(clone):
    dirs[:] = [d for d in dirs if d != ".git" and d != "target"]
    for name in files:
        p = os.path.join(root, name)
        if name == "Cargo.toml":
            src = open(p).read()
            out, added = [], False
            for line in src.splitlines(True):
                if dep.match(line):
                    if not added:
                        out.append(f'omnizip = {{ path = "{path}" }}\n')
                        added = True
                    continue
                out.append(line)
            if added:
                open(p, "w").write("".join(out))
        elif name.endswith(".rs"):
            src = open(p).read()
            dst = pat.sub(lambda m: "omnizip::" + m.group(1) + "::", src)
            if dst != src:
                open(p, "w").write(dst)
PY

echo "==> running the LimniFS suite (release, full workspace)"
cd "$CLONE"
# Their slowest suites take ~4 minutes each; the CI job's timeout
# bounds the pathological-hang class this gate exists to catch.
cargo test --release --workspace

echo "==> downstream gate PASSED at limnifs@$REF"
