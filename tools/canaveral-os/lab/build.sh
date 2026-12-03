#!/bin/sh
# Build one Canaveral OS release inside the lab VM.
# Usage: build.sh VERSION [--broken]
# Output: ~/canaveral-os/releases/VERSION/
set -eu
version=$1
case $version in ''|*[!A-Za-z0-9-]*) echo "invalid version: $version" >&2; exit 2 ;; esac
broken=${2:-}
src=${CANAVERAL_OS_SRC:-/src/tools/canaveral-os}
work=${CANAVERAL_OS_WORK:-$HOME/canaveral-os}
out=$work/releases/$version
rm -rf "$out"
mkdir -p "$work/tree" "$work/cache/packages" "$out"
rsync -a --delete --exclude mkosi.output --exclude mkosi.cache "$src/" "$work/tree/"
set --
if [ "$broken" = --broken ] || [ "${CANAVERAL_OS_BROKEN:-}" = 1 ]; then
  # A deliberately bad release: identical except that its health probe fails.
  mkdir -p "$work/broken/usr/lib/canaveral-os"
  : > "$work/broken/usr/lib/canaveral-os/break-health"
  set -- --extra-tree="$work/broken"
fi
cd "$work/tree"
mkosi --image-version="$version" \
  --package-cache-dir="$work/cache/packages" \
  --cache-dir="$work/cache" \
  --output-dir="$out" \
  "$@" -f build
ls -l "$out"
