#!/usr/bin/env python3
"""Generate an interoperability matrix for ozip archives and foreign tools.

Builds archives with ozip and verifies they open in available reference tools
(7zz, bsdtar, GNU tar, Python zipfile/tarfile), and creates foreign archives
to verify ozip can extract them. Emits JSON.
"""
import argparse
import json
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile
from pathlib import Path


def run(cmd, cwd=None):
    return subprocess.run(cmd, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)


def tool_exists(name):
    return shutil.which(name) is not None


def make_input(root: Path):
    (root / "docs").mkdir(parents=True, exist_ok=True)
    (root / "docs" / "readme.txt").write_text("interop matrix payload\n" * 40)
    (root / "data.bin").write_bytes(bytes(range(256)) * 8)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--ozip", default="target/release/ozip")
    parser.add_argument("--output", default="interop-matrix.json")
    args = parser.parse_args()
    ozip = str(Path(args.ozip).resolve())
    if not Path(ozip).exists():
        print(f"ozip binary not found: {ozip}", file=sys.stderr)
        return 2
    rows = []

    def record(fmt, creator, reader, ok, detail=""):
        rows.append({"format": fmt, "creator": creator, "reader": reader, "ok": bool(ok), "detail": detail})

    with tempfile.TemporaryDirectory(prefix="omnizip-interop-") as tmp:
        base = Path(tmp)
        src = base / "src"
        make_input(src)

        formats = [("tar", "tar"), ("tar.gz", "tgz"), ("zip", "zip"), ("7z", "7z")]
        for fmt, ext in formats:
            archive = base / f"ours.{ext}"
            res = run([ozip, "c", str(archive), "docs", "data.bin"], cwd=src)
            if res.returncode != 0 or not archive.exists():
                record(fmt, "ozip", "ozip-create", False, res.stderr.strip()[:200])
                continue
            record(fmt, "ozip", "ozip-create", True)

            # 7zz reader
            if tool_exists("7zz"):
                out = base / f"7zz-{ext}"
                r = run(["7zz", "x", "-y", f"-o{out}", str(archive)])
                if r.returncode == 0 and fmt == "tar.gz":
                    # 7zz extracts the outer gzip member to a .tar; extract it.
                    inner = sorted(out.glob("*.tar")) + sorted(base.glob("*.tar"))
                    if inner:
                        r2 = run(["7zz", "x", "-y", f"-o{out}", str(inner[0])])
                        r = r2 if r2.returncode != 0 else r
                ok = r.returncode == 0 and (out / "docs" / "readme.txt").exists()
                record(fmt, "ozip", "7zz", ok, "" if ok else r.stderr.strip()[:200])
            if tool_exists("bsdtar"):
                out = base / f"bsdtar-{ext}"
                out.mkdir()
                r = run(["bsdtar", "-xf", str(archive), "-C", str(out)])
                ok = r.returncode == 0 and (out / "docs" / "readme.txt").exists()
                record(fmt, "ozip", "bsdtar", ok, "" if ok else r.stderr.strip()[:200])
            if tool_exists("tar") and fmt in ("tar", "tar.gz"):
                out = base / f"tar-{ext}"
                out.mkdir()
                r = run(["tar", "-xf", str(archive), "-C", str(out)])
                ok = r.returncode == 0 and (out / "docs" / "readme.txt").exists()
                record(fmt, "ozip", "tar", ok, "" if ok else r.stderr.strip()[:200])
            if fmt == "zip":
                try:
                    with zipfile.ZipFile(archive) as z:
                        ok = "docs/readme.txt" in z.namelist()
                    record(fmt, "ozip", "python-zipfile", ok)
                except Exception as exc:
                    record(fmt, "ozip", "python-zipfile", False, str(exc))
            if fmt == "tar":
                try:
                    with tarfile.open(archive, "r:") as t:
                        ok = "docs/readme.txt" in t.getnames()
                    record(fmt, "ozip", "python-tarfile", ok)
                except Exception as exc:
                    record(fmt, "ozip", "python-tarfile", False, str(exc))

        # Foreign archives -> ozip extraction.
        foreign_zip = base / "foreign.zip"
        with zipfile.ZipFile(foreign_zip, "w", zipfile.ZIP_DEFLATED) as z:
            z.write(src / "docs" / "readme.txt", "docs/readme.txt")
            z.write(src / "data.bin", "data.bin")
        out = base / "ozip-from-python-zip"
        r = run([ozip, "x", str(foreign_zip), "-C", str(out)])
        record("zip", "python-zipfile", "ozip", r.returncode == 0 and (out / "docs" / "readme.txt").exists(), r.stderr.strip()[:200])

        foreign_tar = base / "foreign.tar"
        with tarfile.open(foreign_tar, "w") as t:
            t.add(src / "docs", arcname="docs")
            t.add(src / "data.bin", arcname="data.bin")
        out = base / "ozip-from-python-tar"
        r = run([ozip, "x", str(foreign_tar), "-C", str(out)])
        record("tar", "python-tarfile", "ozip", r.returncode == 0 and (out / "docs" / "readme.txt").exists(), r.stderr.strip()[:200])

        if tool_exists("bsdtar"):
            foreign_tar = base / "foreign-bsdtar.tar.gz"
            r = run(["bsdtar", "-czf", str(foreign_tar), "docs", "data.bin"], cwd=src)
            if r.returncode == 0:
                out = base / "ozip-from-bsdtar-tgz"
                r2 = run([ozip, "x", str(foreign_tar), "-C", str(out)])
                record("tar.gz", "bsdtar", "ozip", r2.returncode == 0 and (out / "docs" / "readme.txt").exists(), r2.stderr.strip()[:200])
        if tool_exists("7zz"):
            foreign_7z = base / "foreign.7z"
            r = run(["7zz", "a", "-y", str(foreign_7z), "docs", "data.bin"], cwd=src)
            if r.returncode == 0:
                out = base / "ozip-from-7zz"
                r2 = run([ozip, "x", str(foreign_7z), "-C", str(out)])
                record("7z", "7zz", "ozip", r2.returncode == 0 and (out / "docs" / "readme.txt").exists(), r2.stderr.strip()[:200])

    payload = {"generated_by": "scripts/interop_matrix.py", "rows": rows}
    Path(args.output).write_text(json.dumps(payload, indent=2) + "\n")
    failures = [r for r in rows if not r["ok"]]
    print(f"interop matrix: {len(rows) - len(failures)}/{len(rows)} passed; wrote {args.output}")
    for row in failures:
        print(f"FAIL {row['format']} {row['creator']} -> {row['reader']}: {row['detail']}", file=sys.stderr)
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
