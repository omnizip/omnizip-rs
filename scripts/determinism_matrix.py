#!/usr/bin/env python3
"""Cross-runtime determinism matrix.

Encodes fixed fixtures in Rust (ozip), Python (omnizip wheel), Ruby (omnizip
gem) and Node.js (omnizip WASM package) and compares output length and SHA-256
against the recorded vectors in tests/determinism/runtime_vectors.json.
"""
import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def run_bytes(cmd, stdin=b"", env=None):
    res = subprocess.run(cmd, input=stdin, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env)
    if res.returncode != 0:
        raise RuntimeError(res.stderr.decode("utf-8", "replace").strip()[:300])
    return res.stdout


def fixture_bytes(name):
    if name == "text_repeated":
        return b"omnizip determinism vector\n" * 4
    if name == "binary_small":
        return bytes(range(256))
    raise ValueError(f"unknown fixture {name}")


def rust_encode(helper, codec, level, data):
    args = [str(helper), codec, "" if level is None else str(level)]
    return run_bytes(args, data)


def python_encode(codec, level, data):
    code = (
        "import sys,omnizip;"
        "c=sys.argv[1];l=None if sys.argv[2]=='' else int(sys.argv[2]);"
        "sys.stdout.buffer.write(omnizip.compress(sys.stdin.buffer.read(),c,level=l))"
    )
    return run_bytes([sys.executable, "-c", code, codec, "" if level is None else str(level)], data)


def ruby_encode(codec, level, data):
    code = (
        'require "omnizip"; '
        'c = ARGV[0]; l = ARGV[1].to_s.empty? ? 6 : ARGV[1].to_i; '
        'data = $stdin.binmode.read; '
        'out = Omnizip::Backends.compress(c, data, l) { raise "ruby core fallback unavailable" }; '
        '$stdout.binmode.write(out)'
    )
    return run_bytes(["ruby", "-e", code, codec, "" if level is None else str(level)], data)

def node_encode(node_module, codec, level, data):
    script = ROOT / "scripts" / "determinism_node.mjs"
    args = ["node", str(script), str(node_module), codec, "" if level is None else str(level)]
    return run_bytes(args, data)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--rust-helper", default=None)
    parser.add_argument("--node-module", default=None)
    parser.add_argument("--allow-missing", action="store_true")
    parser.add_argument("--output", default="determinism-matrix.json")
    args = parser.parse_args()

    vectors = json.loads((ROOT / "tests/determinism/runtime_vectors.json").read_text())
    runtimes = {}
    missing = []
    rust_helper = Path(args.rust_helper) if args.rust_helper else None
    if rust_helper is not None and not rust_helper.exists() and Path(f"{rust_helper}.exe").exists():
        rust_helper = Path(f"{rust_helper}.exe")
    if rust_helper is not None and rust_helper.exists():
        runtimes["rust"] = lambda c, l, d: rust_encode(rust_helper, c, l, d)
    else:
        missing.append("rust")
    try:
        import omnizip  # noqa: F401
        runtimes["python"] = python_encode
    except Exception:
        missing.append("python")
    if shutil.which("ruby"):
        runtimes["ruby"] = ruby_encode
    else:
        missing.append("ruby")
    if args.node_module and Path(args.node_module).exists() and shutil.which("node"):
        runtimes["node"] = lambda c, l, d: node_encode(args.node_module, c, l, d)
    else:
        missing.append("node")

    if missing and not args.allow_missing:
        print(f"missing runtimes: {', '.join(missing)}", file=sys.stderr)
        return 2

    rows = []
    failures = 0
    for vec in vectors:
        if "error" in vec:
            continue
        data = fixture_bytes(vec["fixture"])
        for runtime, encode in sorted(runtimes.items()):
            if runtime == "ruby" and vec["codec"] == "lz4":
                rows.append({"fixture": vec["fixture"], "codec": vec["codec"], "level": vec["level"], "runtime": runtime, "skipped": True, "reason": "Ruby binding does not expose LZ4"})
                continue
            try:
                out = encode(vec["codec"], vec["level"], data)
                digest = hashlib.sha256(out).hexdigest()
                ok = digest == vec["sha256"] and len(out) == vec["output_len"]
            except Exception as exc:
                digest, len_out, ok = "", 0, False
                rows.append({"fixture": vec["fixture"], "codec": vec["codec"], "level": vec["level"], "runtime": runtime, "ok": False, "error": str(exc)})
                failures += 1
                continue
            if not ok:
                failures += 1
            rows.append({"fixture": vec["fixture"], "codec": vec["codec"], "level": vec["level"], "runtime": runtime, "output_len": len(out), "sha256": digest, "ok": ok})
    payload = {"generated_by": "scripts/determinism_matrix.py", "runtimes": sorted(runtimes), "missing": missing, "rows": rows}
    Path(args.output).write_text(json.dumps(payload, indent=2) + "\n")
    print(f"determinism matrix: {len(rows) - failures}/{len(rows)} passed across runtimes {sorted(runtimes)}; wrote {args.output}")
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
