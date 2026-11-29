#!/bin/bash
# Library size check: encoder + decoder at most 2,064 KiB, decoder alone at most 1,056 KiB (each minus
# an empty binary). Usage: research/tools/sizecheck/check.sh   (exit 1 if over budget)
set -e
cd "$(dirname "$0")"
ROOT="$(cd ../../.. && pwd -P)"
LOGICAL="$(cd ../../.. && pwd -L)"
REMAP="--remap-path-prefix=$ROOT=ndelta"
if [ "$LOGICAL" != "$ROOT" ]; then
  REMAP="$REMAP --remap-path-prefix=$LOGICAL=ndelta"
fi
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }$REMAP"
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$ROOT/target/sizecheck}
size() { cargo build -q --release $1 && stat -c%s "$CARGO_TARGET_DIR/release/ndelta-sizecheck"; }
empty=$(size "")
full=$(( $(size "--features encoder") - empty ))
dec=$(( $(size "--features decoder") - empty ))
echo "encoder + decoder $full bytes (budget 2113536), decoder alone $dec bytes (budget 1081344)"
ok=$([ $full -le 2113536 ] && [ $dec -le 1081344 ] && echo 1 || echo 0)
# What each feature costs: the default features less that one (PER_FEATURE=1).
if [ -n "$PER_FEATURE" ]; then
  all="std cm containers corrections xz zstd base64 jvm fonts words"
  for f in $all; do
    rest=$(echo $all | tr ' ' '\n' | grep -vx $f | grep -v '^$' | tr '\n' ',')
    # Features that need the one switched off go too.
    case $f in containers) rest=$(echo $rest | sed 's/corrections,//;s/xz,//;s/zstd,//');; esac
    fe=$(( full - ($(size "--no-default-features --features encoder,$rest") - empty) ))
    fd=$(( dec - ($(size "--no-default-features --features decoder,$rest") - empty) ))
    echo "  without $f: encoder + decoder -$fe, decoder -$fd"
  done
fi
[ $ok = 1 ]
