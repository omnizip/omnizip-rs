#!/bin/bash -eu
# Build the omnizip cargo-fuzz targets for OSS-Fuzz.
#
# Target location in google/oss-fuzz: projects/omnizip/build.sh
# Status: staged in this repository; not yet submitted. See oss-fuzz/README.md.
#
# The workspace fuzz project lives in tests/fuzz (a standalone cargo-fuzz
# workspace with its targets under tests/fuzz/targets/), so cargo-fuzz is
# pointed at it with --fuzz-dir. Every target listed under [[bin]] in
# tests/fuzz/Cargo.toml is copied to $OUT.

cd "$SRC/omnizip-rs"

cargo fuzz build -O --fuzz-dir tests/fuzz

FUZZ_TARGET_DIR="tests/fuzz/target/x86_64-unknown-linux-gnu/release"
for target_file in tests/fuzz/targets/*.rs; do
  target="$(basename "${target_file%.rs}")"
  # support.rs is a shared helper module included by the fuzz targets.
  if [ "$target" = "support" ]; then
    continue
  fi
  cp "$FUZZ_TARGET_DIR/$target" "$OUT/"
done
