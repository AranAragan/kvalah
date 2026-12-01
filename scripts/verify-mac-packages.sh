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

verify_bundle() {
  local app=$1
  local bundle_version=${version%%[-+]*}
  test "$(/usr/bin/plutil -extract CFBundleShortVersionString raw -o - "$app/Contents/Info.plist")" = "$bundle_version"
  test "$(/usr/bin/plutil -extract CFBundleVersion raw -o - "$app/Contents/Info.plist")" = "$bundle_version"
  node -e 'const fs=require("node:fs"); if(JSON.parse(fs.readFileSync(process.argv[1],"utf8")).version!==process.argv[2]) process.exit(1)' \
    "$app/Contents/Resources/app/package.json" "$version"
  codesign --verify --deep --strict --verbose=2 "$app"
}

hdiutil verify "$prefix.dmg"
hdiutil attach -readonly -nobrowse -mountpoint "$mount" "$prefix.dmg"
mounted=true
verify_bundle "$mount/kvalah.app"

ditto -x -k "$prefix.zip" "$scratch/zip"
verify_bundle "$scratch/zip/kvalah.app"

if [[ "${4:-}" == launch ]]; then
  KVALAH_TEST_ROOT="$scratch/profile" KVALAH_SMOKE_TEST=1 "$mount/kvalah.app/Contents/MacOS/kvalah"
  test -f "$scratch/profile/smoke-result.json"
fi
