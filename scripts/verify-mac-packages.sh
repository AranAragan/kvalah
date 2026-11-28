#!/usr/bin/env bash
set -euo pipefail

release_dir=${1:?Provide the directory containing the macOS packages}
version=${2:?Provide the package version}
arch=${3:?Provide the package architecture}
prefix="$release_dir/kvalah-$version-mac-$arch"
scratch=$(mktemp -d)
mount="$scratch/image"
mounted=false

cleanup() {
  if "$mounted"; then
    hdiutil detach "$mount" || return
  fi
  rm -rf -- "$scratch"
}
trap cleanup EXIT
mkdir "$mount"

hdiutil verify "$prefix.dmg"
hdiutil attach -readonly -nobrowse -mountpoint "$mount" "$prefix.dmg"
mounted=true
codesign --verify --deep --strict --verbose=2 "$mount/kvalah.app"

ditto -x -k "$prefix.zip" "$scratch/zip"
codesign --verify --deep --strict --verbose=2 "$scratch/zip/kvalah.app"

if [[ "${4:-}" == launch ]]; then
  KVALAH_TEST_ROOT="$scratch/profile" KVALAH_SMOKE_TEST=1 "$mount/kvalah.app/Contents/MacOS/kvalah"
  test -f "$scratch/profile/smoke-result.json"
fi
