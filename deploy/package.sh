#!/bin/sh
# Package a release build into dist/hkgeotiles-server-<target>.tar.gz plus a
# .sha256 file, in the layout install.sh expects.
#
#   cargo build --release --locked --target <target>
#   deploy/package.sh <target> [target-dir]
set -eu

target="${1:?usage: package.sh <target> [target-dir]}"
target_dir="${2:-target}"
name="hkgeotiles-server"
root=$(cd "$(dirname "$0")/.." && pwd)
bin="$root/$target_dir/$target/release/$name"
[ -f "$bin" ] || bin="$root/$target_dir/release/$name"
[ -f "$bin" ] || {
  echo "release binary not found for $target" >&2
  exit 1
}

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
pkg="$stage/$name-$target"
mkdir -p "$pkg/deploy" "$root/dist"
cp "$bin" "$pkg/$name"
cp "$root/README.md" "$root/config.example.toml" "$pkg/"
cp "$root/deploy/hkgeotiles.service" "$pkg/deploy/"

asset="$name-$target.tar.gz"
tar -C "$stage" -czf "$root/dist/$asset" "$name-$target"
(
  cd "$root/dist"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$asset" >"$asset.sha256"
  else
    shasum -a 256 "$asset" >"$asset.sha256"
  fi
)
echo "dist/$asset"
