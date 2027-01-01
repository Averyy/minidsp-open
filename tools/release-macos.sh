#!/usr/bin/env bash
set -euo pipefail

usage="usage: tools/release-macos.sh X.Y.Z [--no-upload DIR]"
version="${1:?$usage}"
keep=""
if [ "${2:-}" = "--no-upload" ]; then
  mkdir -p "${3:?$usage}"
  keep="$(cd "$3" && pwd)"
elif [ $# -gt 1 ]; then
  echo "$usage" >&2
  exit 2
fi

root="$(cd "$(dirname "$0")/.." && pwd)"
work="$(cd "$(mktemp -d)" && pwd -P)"
source="$work/source"
trap 'cd "$root"; git -C "$root" worktree remove --force "$source" 2>/dev/null || true; rm -rf "$work"' EXIT

git -C "$root" worktree add --quiet --detach "$source" "v$version"
cd "$source"
export RUSTFLAGS="--remap-path-prefix=$HOME=home --remap-path-prefix=$source=minidsp-open"
mkdir "$work/out"
for target in aarch64-apple-darwin x86_64-apple-darwin; do
  rustup target add "$target"
  CARGO_TARGET_DIR="$root/target" cargo build --release --locked \
    --package minidsp-app --bin minidsp --target "$target"
  if strings "$root/target/$target/release/minidsp" | grep -F "$HOME"; then
    echo "minidsp contains paths of this Mac" >&2
    exit 1
  fi
  COPYFILE_DISABLE=1 tar -czf "$work/out/minidsp-$version-$target.tar.gz" \
    --uid 0 --gid 0 --uname root --gname wheel \
    -C "$root/target/$target/release" minidsp
done
"$root/target/aarch64-apple-darwin/release/minidsp" -V | grep -Fx "minidsp $version"

if [ -n "$keep" ]; then
  cp "$work"/out/*.tar.gz "$keep/"
  exit
fi

cd "$root"
gh release download "v$version" --pattern SHA256SUMS --dir "$work"
cd "$work/out"
{
  grep -v -- "-apple-darwin.tar.gz" "$work/SHA256SUMS"
  shasum -a 256 -- *.tar.gz
} | LC_ALL=C sort -k 2 > SHA256SUMS
cd "$root"
gh release upload "v$version" --clobber "$work"/out/*
