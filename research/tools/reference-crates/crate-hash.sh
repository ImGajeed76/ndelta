#!/usr/bin/env bash
# crate-hash.sh [--check] [commit] : the version and source-tree SHA-256 FORMAT.md ("Conformance")
# lists for each reference crate at `commit` (default HEAD), read from git without a checkout; with
# --check, compares them with FORMAT.md's table at that commit (exit 1 on a difference). Run at the
# freeze tag to fill the table, and again on the tag to check it.
#
# The hash of a crate is the SHA-256 of a listing of every file git tracks under crates/<crate>/
# at that commit: one line per file, "<sha256 of the file's bytes, lower-case hex>  <path>\n"
# (two spaces), the path relative to crates/<crate>/ with "/" separators and no leading "./",
# lines sorted by path in byte order. From a checkout the same is
#   cd crates/<crate> && git ls-files -z | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum
# and from a plain copy of the crate's files (only those, no target/):
#   cd <copy> && find . -type f -printf '%P\0' | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum
set -e
check=0
[ "$1" = --check ] && { check=1; shift; }
rev=${1:-HEAD}
cd "$(git rev-parse --show-toplevel)"
for crate in ndelta-deflate ndelta-xz ndelta-zstd; do
  version=$(git show "$rev:crates/$crate/Cargo.toml" | sed -n 's/^version = "\(.*\)"/\1/p' | head -1)
  sum=$(git ls-tree -r -z --name-only "$rev" -- "crates/$crate/" | LC_ALL=C sort -z | while IFS= read -r -d '' path; do
    printf '%s  %s\n' "$(git show "$rev:$path" | sha256sum | cut -d' ' -f1)" "${path#crates/$crate/}"
  done | sha256sum | cut -d' ' -f1)
  if [ $check = 1 ]; then
    git show "$rev:research/FORMAT.md" | grep -qF "| \`$crate\` | $version | \`$sum\` |" \
      && echo "$crate ok" || { echo "$crate: FORMAT.md lacks | \`$crate\` | $version | \`$sum\` |"; bad=1; }
  else
    echo "| \`$crate\` | $version | \`$sum\` |"
  fi
done
[ -z "$bad" ]
