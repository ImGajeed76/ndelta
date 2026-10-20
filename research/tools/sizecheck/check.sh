#!/bin/bash
# Library size check: encoder + decoder at most 2 MiB, decoder alone at most 1 MiB (each minus
# an empty binary). Usage: research/tools/sizecheck/check.sh   (exit 1 if over budget)
set -e
cd "$(dirname "$0")"
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$(cd ../../.. && pwd -P)/target/sizecheck}
size() { cargo build -q --release $1 && stat -c%s "$CARGO_TARGET_DIR/release/ndelta-sizecheck"; }
empty=$(size "")
full=$(( $(size "--features encoder") - empty ))
dec=$(( $(size "--features decoder") - empty ))
echo "encoder + decoder $full bytes (budget 2097152), decoder alone $dec bytes (budget 1048576)"
[ $full -le 2097152 ] && [ $dec -le 1048576 ]
