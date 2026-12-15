#!/bin/sh
# Write the Homebrew formula for one release, from the release's .sha256 files.
#
#   packaging/homebrew/render-formula.sh VERSION DIST_DIR > birdd.rb
#
# DIST_DIR holds birdd-VERSION-macos-arm64.tar.gz.sha256 and
# birdd-VERSION-macos-x86_64.tar.gz.sha256. Prints the formula; changes no file.
set -eu

if [ "$#" -ne 2 ]; then
  echo "usage: $0 VERSION DIST_DIR" >&2
  exit 2
fi
version=$1 dist=$2
here=$(cd "$(dirname "$0")" && pwd)
template="$here/birdd.rb"

sum() {
  file="$dist/birdd-$version-$1.tar.gz.sha256"
  [ -f "$file" ] || { echo "missing $file" >&2; exit 1; }
  value=$(awk '{print $1}' "$file")
  printf '%s' "$value" | grep -Eq '^[0-9a-f]{64}$' || { echo "bad checksum in $file" >&2; exit 1; }
  printf '%s' "$value"
}
arm=$(sum macos-arm64)
intel=$(sum macos-x86_64)
old=$(sed -n 's/^  version "\(.*\)"$/\1/p' "$template")
[ -n "$old" ] || { echo "no version line in $template" >&2; exit 1; }
old_re=$(printf '%s' "$old" | sed 's/[.]/\\./g')

sed -e "s/^  version \"$old_re\"$/  version \"$version\"/" \
    -e "s#/download/v$old_re/birdd-$old_re-#/download/v$version/birdd-$version-#" \
    -e "s/sha256 \"[0-9a-f]*\" # macos-arm64/sha256 \"$arm\" # macos-arm64/" \
    -e "s/sha256 \"[0-9a-f]*\" # macos-x86_64/sha256 \"$intel\" # macos-x86_64/" \
    "$template"
