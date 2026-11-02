#!/bin/sh
# Inputs that once crashed a fuzz target, run through it again (needs cargo-fuzz and nightly):
# fuzz/regress/<target>/<input>. Exits non-zero at the first one that fails.
set -e
cd "$(dirname "$0")/.."
for dir in fuzz/regress/*/; do
    target=$(basename "$dir")
    for input in "$dir"*; do
        cargo +nightly fuzz run "$target" "$input" >/dev/null 2>&1 || { echo "FAIL $target $input"; exit 1; }
        echo "ok $target $(basename "$input")"
    done
done
