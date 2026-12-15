#!/bin/sh
# Package release binaries into birdd-VERSION-PLATFORM.tar.gz with a .sha256 beside it.
#
#   packaging/package.sh VERSION PLATFORM BIN_DIR OUT_DIR
#
# PLATFORM is macos-arm64 or macos-x86_64. BIN_DIR holds the built bird and birdd
# (for example target/aarch64-apple-darwin/release). The archive holds one folder,
# birdd-VERSION-PLATFORM/, with bird, birdd, the licenses and the docs. It writes
# only into OUT_DIR and uploads nothing.
set -eu

if [ "$#" -ne 4 ]; then
  echo "usage: $0 VERSION PLATFORM BIN_DIR OUT_DIR" >&2
  exit 2
fi
version=$1 platform=$2 bin_dir=$3 out_dir=$4
root=$(cd "$(dirname "$0")/.." && pwd)
name="birdd-$version-$platform"

case "$platform" in
  macos-arm64) want=arm64 ;;
  macos-x86_64) want=x86_64 ;;
  *) echo "unknown platform: $platform" >&2; exit 2 ;;
esac

for b in bird birdd; do
  [ -x "$bin_dir/$b" ] || { echo "missing executable: $bin_dir/$b" >&2; exit 1; }
  arch=$(lipo -archs "$bin_dir/$b")
  [ "$arch" = "$want" ] || { echo "$bin_dir/$b is $arch, expected $want" >&2; exit 1; }
done

mkdir -p "$out_dir"
out_dir=$(cd "$out_dir" && pwd)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -m 0755 "$stage/$name"
for b in bird birdd; do
  install -m 0755 "$bin_dir/$b" "$stage/$name/$b"
done
for f in LICENSE LICENSES.md README.md INSTALL.md AGENTS.md; do
  install -m 0644 "$root/$f" "$stage/$name/$f"
done

(cd "$stage" && COPYFILE_DISABLE=1 tar --uid 0 --gid 0 --uname root --gname wheel -czf "$out_dir/$name.tar.gz" "$name")
(cd "$out_dir" && shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256")
echo "$out_dir/$name.tar.gz"
