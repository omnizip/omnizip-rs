#!/bin/bash
# Publish all omnizip-rs crates to crates.io.
# Run this after the 24-hour rate limit resets.
set -e

CRATES=(
    omnizip
    omnizip-ffi
)

echo "Publishing ${#CRATES[@]} crates..."
for crate in "${CRATES[@]}"; do
    echo -n "  $crate... "
    if cargo publish -p "$crate" 2>&1 | grep -q "Published"; then
        echo "OK"
    else
        echo "FAILED (see above)"
    fi
done
echo "Done."
