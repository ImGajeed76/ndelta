#!/bin/sh
# Inputs that once crashed a fuzz target, run through it again (needs cargo-fuzz and nightly):
# fuzz/regress/<target>/<input>. Exits non-zero at the first one that fails.
set -e
# cargo-fuzz builds release targets in one codegen unit, which took the library's compile past
# 1.5 GB; 8 units peak at 1.0 GB (with -j 1) and replay a decode corpus as fast (211-235 s for
# 6,806 inputs at 4, 8 and 16 units). Build and run other targets the same way:
#   cargo +nightly fuzz run --codegen-units 8 <target>
FUZZ_CGU=${FUZZ_CGU:-8}
cd "$(dirname "$0")/.."
for dir in fuzz/regress/*/; do
    target=$(basename "$dir")
    for input in "$dir"*; do
        cargo +nightly fuzz run --codegen-units "$FUZZ_CGU" "$target" "$input" >/dev/null 2>&1 || { echo "FAIL $target $input"; exit 1; }
        echo "ok $target $(basename "$input")"
    done
done
