#!/usr/bin/env python3
"""Regenerate the frozen Zstandard tranche fixtures (omnizip-rs #1033).

The fixtures under ``omnizip/tests/fixtures/zstd/`` pin interoperability
with the reference tools; the Rust tests decode them without needing
those tools installed:

- ``seekable_ref.zst`` / ``seekable_ref.raw``: produced by the zstd
  contrib seekable-format example ``seekable_compression`` (compiled
  from ``contrib/seekable_format/examples/seekable_compression.c`` +
  ``zstdseek_compress.c`` against libzstd 1.6.0), frame size 4096,
  level 5. That tool enables the seek-table checksum flag.
- ``patch_ref.zst`` / ``patch_ref.base`` / ``patch_ref.target``:
  ``zstd --patch-from=patch_ref.base -19 patch_ref.target``.
- ``dcz_ref.bin`` / ``dcz_ref.dict`` / ``dcz_ref.raw``: RFC 9842 §5
  framing — the 40-byte header (skippable magic 0x184D2A5E + 32-byte
  length + SHA-256 of the dictionary) followed by ``zstd -D
  dcz_ref.dict -19 dcz_ref.raw``.

Usage:
    scripts/generate_zstd_tranche_fixtures.py \\
        --out-dir omnizip/tests/fixtures/zstd \\
        --seekable-compress /path/to/seekable_compress

``--zstd`` defaults to ``zstd`` on PATH.
"""

from __future__ import annotations

import argparse
import hashlib
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

MAGIC_DCZ = bytes([0x5E, 0x2A, 0x4D, 0x18, 0x20, 0x00, 0x00, 0x00])


def xorshift_bytes(n: int, seed: int) -> bytes:
    """Deterministic xorshift64 byte stream (independent of Python RNG)."""
    x = seed & 0xFFFFFFFFFFFFFFFF
    out = bytearray()
    while len(out) < n:
        x ^= (x << 13) & 0xFFFFFFFFFFFFFFFF
        x ^= x >> 7
        x ^= (x << 17) & 0xFFFFFFFFFFFFFFFF
        out.append((x >> 24) & 0xFF)
    return bytes(out[:n])


def seekable_raw() -> bytes:
    words = [
        "seekable",
        "frame",
        "record",
        "zstandard",
        "checksum",
        "table",
        "offset",
        "archive",
    ]
    chunks = []
    i = 0
    size = 0
    while size < 12_000:
        line = f"seekable record {i:04d}: {words[i % len(words)]} {i * 37 % 10007}\n"
        chunks.append(line)
        size += len(line)
        i += 1
    return "".join(chunks).encode()[:12_000]


def patch_corpus() -> tuple[bytes, bytes]:
    base = xorshift_bytes(6_000, 0x1033_5EED_1234_ABCD)
    target = bytearray(base)
    for off in (100, 1_700, 3_500, 5_000):
        target[off] ^= 0x5A
    tail = b"".join(
        f"appended target tail line {i:03d}\n".encode() for i in range(12)
    )
    return base, bytes(target) + tail


def dcz_corpus() -> tuple[bytes, bytes]:
    lines = []
    i = 0
    size = 0
    while size < 4_000:
        line = f"dcz dictionary line {i:03d}: compression dictionary transport rfc 9842\n"
        lines.append(line)
        size += len(line)
        i += 1
    dictionary = "".join(lines).encode()[:4_000]
    raw = dictionary + b"".join(
        f"dcz payload continuation {i:03d}: delta content beyond the dictionary\n".encode()
        for i in range(6)
    )
    return dictionary, raw


def run(cmd: list[str]) -> None:
    subprocess.run(cmd, check=True)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--out-dir",
        default="omnizip/tests/fixtures/zstd",
        type=Path,
        help="directory to write fixtures into",
    )
    parser.add_argument("--zstd", default="zstd", help="zstd CLI path")
    parser.add_argument(
        "--seekable-compress",
        required=True,
        help="path to the zstd contrib seekable_compression example binary",
    )
    args = parser.parse_args()

    out_dir: Path = args.out_dir
    out_dir.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="omnizip-zstd-fixtures-") as tmp:
        tmp_dir = Path(tmp)

        # Seekable reference fixture.
        raw = seekable_raw()
        (out_dir / "seekable_ref.raw").write_bytes(raw)
        seek_src = tmp_dir / "seekable_input.bin"
        seek_src.write_bytes(raw)
        run([args.seekable_compress, str(seek_src), "4096", "5"])
        shutil.copyfile(tmp_dir / "seekable_input.bin.zst", out_dir / "seekable_ref.zst")

        # Patch-from reference fixture.
        base, target = patch_corpus()
        (out_dir / "patch_ref.base").write_bytes(base)
        (out_dir / "patch_ref.target").write_bytes(target)
        run(
            [
                args.zstd,
                "-q",
                "-f",
                f"--patch-from={out_dir / 'patch_ref.base'}",
                "-19",
                str(out_dir / "patch_ref.target"),
                "-o",
                str(out_dir / "patch_ref.zst"),
            ]
        )

        # RFC 9842 dcz reference fixture.
        dictionary, dcz_raw = dcz_corpus()
        (out_dir / "dcz_ref.dict").write_bytes(dictionary)
        (out_dir / "dcz_ref.raw").write_bytes(dcz_raw)
        dict_file = out_dir / "dcz_ref.dict"
        dict_link = tmp_dir / "dcz_ref.dict"
        shutil.copyfile(dict_file, dict_link)
        raw_file = out_dir / "dcz_ref.raw"
        frame_file = tmp_dir / "dcz_frame.zst"
        run(
            [
                args.zstd,
                "-q",
                "-f",
                "-D",
                str(dict_link),
                "-19",
                str(raw_file),
                "-o",
                str(frame_file),
            ]
        )
        header = MAGIC_DCZ + hashlib.sha256(dictionary).digest()
        payload = frame_file.read_bytes()
        (out_dir / "dcz_ref.bin").write_bytes(header + payload)

    for name in (
        "seekable_ref.raw",
        "seekable_ref.zst",
        "patch_ref.base",
        "patch_ref.target",
        "patch_ref.zst",
        "dcz_ref.dict",
        "dcz_ref.raw",
        "dcz_ref.bin",
    ):
        path = out_dir / name
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        print(f"{path}: {path.stat().st_size} bytes sha256={digest}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
