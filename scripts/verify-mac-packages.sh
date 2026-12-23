#!/usr/bin/env bash
set -euo pipefail

release_dir=${1:?Provide the directory containing the macOS packages}
version=${2:?Provide the package version}
arch=${3:?Provide the package architecture}
mode=${4:?Provide --distribution or --development}
launch=${5:-}
[[ $(uname -s) == Darwin ]] || { echo 'Native macOS verification requires macOS' >&2; exit 1; }
[[ "$mode" == --distribution || "$mode" == --development ]] || exit 2
[[ "$arch" == arm64 || "$arch" == x64 ]] || exit 2
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.+-]+)?$ ]] || exit 2
[[ -z "$launch" || "$launch" == --launch ]] || exit 2
native_arch=$arch
if [[ "$arch" == x64 ]]; then native_arch=x86_64; fi
if [[ "$mode" == --distribution && "$arch" == arm64 ]]; then
  [[ "$launch" == --launch && $(uname -m) == arm64 ]] || { echo 'An ARM64 release requires launching the unpacked ZIP on ARM64' >&2; exit 1; }
fi

release_dir=$(cd "$release_dir" && pwd -P)
scripts_dir=$(cd "$(dirname "$0")" && pwd -P)
stem="kvalah-$version-mac-$arch"
prefix="$release_dir/$stem"
scratch=$(mktemp -d)
mount="$scratch/image"
mounted=false

detach_image() {
  local delay
  "$mounted" || return 0
  for delay in 0 1 2 4 8; do
    sleep "$delay"
    if /usr/bin/hdiutil detach "$mount"; then
      mounted=false
      return 0
    fi
  done
  return 1
}

cleanup() {
  detach_image || return 1
  rm -rf -- "$scratch"
}
trap cleanup EXIT
mkdir "$mount" "$scratch/zip"

verify_bundle() {
  local app=$1
  local executable
  executable=$(/usr/bin/plutil -extract CFBundleExecutable raw -o - "$app/Contents/Info.plist")
  test "$executable" = kvalah
  test -x "$app/Contents/MacOS/$executable"
  test "$(/usr/bin/lipo -archs "$app/Contents/MacOS/$executable")" = "$native_arch"
  node "$scripts_dir/verify-package-licenses.mjs" "$app/Contents/Resources/app"
  /usr/bin/codesign --verify --deep --strict --verbose=2 "$app"
}

verify_distribution() {
  local app=$1
  local signature
  signature=$(/usr/bin/codesign --display --verbose=4 "$app" 2>&1)
  grep -q '^Authority=Developer ID Application:' <<< "$signature"
  grep -Eq '^CodeDirectory .*flags=.*\(.*runtime' <<< "$signature"
  /usr/bin/xcrun stapler validate "$app"
  /usr/sbin/spctl --assess --type execute --verbose=4 "$app"
}

verify_entitlements() {
  local app=$1
  local bin
  for bin in "$app/Contents/MacOS/kvalah" "$app/Contents/Frameworks/kvalah Helper (Renderer).app/Contents/MacOS/kvalah Helper (Renderer)"; do
    /usr/bin/codesign --display --entitlements :- "$bin" > "$scratch/entitlements.plist"
    python3 - "$scratch/entitlements.plist" "$bin" <<'PY'
import plistlib
import sys
from pathlib import Path

entitlements = plistlib.loads(Path(sys.argv[1]).read_bytes())
if entitlements.get("com.apple.security.cs.allow-jit") is not True or entitlements.get("com.apple.security.get-task-allow"):
    sys.exit(f"Invalid production entitlements: {sys.argv[2]}")
PY
  done
}

check_smoke() {
  local app=$1
  local profile="$scratch/profile"
  mkdir "$profile"
  # Launch the renamed bundle through LaunchServices, as Finder does.
  node --input-type=module - "$app" "$profile" <<'JS'
import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
const [bundle,profile]=process.argv.slice(2);
const open=spawnSync('/usr/bin/open',['-n','-g','-W','--env',`KVALAH_TEST_ROOT=${profile}`,
  '--env','KVALAH_SMOKE_TEST=1','--stderr',path.join(profile,'native-stderr.log'),bundle],{encoding:'utf8',timeout:90000});
for(const name of ['native-stderr.log','smoke-error.txt']){
  const file=path.join(profile,name);
  if(fs.existsSync(file))process.stderr.write(fs.readFileSync(file,'utf8').slice(-5000));
}
if(open.error)throw open.error;
assert.equal(open.status,0,open.stderr);
const result=JSON.parse(fs.readFileSync(path.join(profile,'smoke-result.json'),'utf8'));
assert.ok(result.composer&&result.review,'The shipped Desktop UI did not initialize');
console.log('LaunchServices and Desktop smoke passed from the extracted ZIP');
JS
}

inspect_zip() {
  if [[ ${KVALAH_CI_MAC_ZIP_RUST_BIN+x} == x ]]; then
    local checker=$KVALAH_CI_MAC_ZIP_RUST_BIN
    if [[ "$checker" != /* || ! -f "$checker" || ! -x "$checker" || -L "$checker" ]]; then
      printf '%s\n' 'Missing or invalid Rust macOS ZIP checker.' >&2
      return 1
    fi
    "$checker" "$@"
  else
    python3 "$scripts_dir/verify-mac-archive.py" "$@"
  fi
}

rm -f -- "$prefix.verified.sha256" "$prefix.verification.json"
# Inspect Unix modes and the link graph before extracting. ditto preserves native ZIP metadata.
inspect_zip "$prefix.zip" "$version" "$arch" > "$scratch/archive.json"
/usr/bin/ditto -x -k "$prefix.zip" "$scratch/zip"
zip_app="$scratch/zip/kvalah.app"
inspect_zip "$prefix.zip" "$version" "$arch" --extracted "$zip_app" > "$scratch/archive.json"
verify_bundle "$zip_app"

/usr/bin/hdiutil verify "$prefix.dmg"
/usr/bin/hdiutil attach -readonly -nobrowse -mountpoint "$mount" "$prefix.dmg"
mounted=true
image_app="$mount/kvalah.app"
verify_bundle "$image_app"
cmp "$zip_app/Contents/MacOS/kvalah" "$image_app/Contents/MacOS/kvalah"

if [[ "$mode" == --distribution ]]; then
  python3 - "$scratch/archive.json" <<'PY'
import json
import sys
from pathlib import Path

report = json.loads(Path(sys.argv[1]).read_text())
team = report["mach_o"]["kvalah.app/Contents/MacOS/kvalah"]["signature"]["team_id"]
for file, properties in report["mach_o"].items():
    signature = properties["signature"]
    if signature["ad_hoc"] or not team or signature["team_id"] != team or signature["cms_bytes"] <= 0:
        sys.exit(f"Developer ID signature is missing: {file}")
    if properties["type"] == 2 and not signature["hardened_runtime"]:
        sys.exit(f"Hardened Runtime is disabled: {file}")
PY
  verify_distribution "$zip_app"
  verify_entitlements "$zip_app"
  verify_distribution "$image_app"
fi

# Release the verified image before asking LaunchServices to discover the
# renamed ZIP bundle. Only the extracted copy is needed for the launch.
detach_image
if [[ "$launch" == --launch ]]; then
  mv "$zip_app" "$scratch/zip/kvalah 4.app"
  check_smoke "$scratch/zip/kvalah 4.app"
fi

# Evidence belongs to the exact packaged bytes. Check it again in the publish job.
(cd "$release_dir" && /usr/bin/shasum -a 256 "$stem.zip" "$stem.dmg") > "$prefix.verified.sha256"
python3 - "$scratch/archive.json" "$prefix.verification.json" "$mode" "$launch" <<'PY'
import json
import sys
from pathlib import Path

report = json.loads(Path(sys.argv[1]).read_text())
report.update(signature_verification="PASS", image_verification="PASS",
              gatekeeper="PASS" if sys.argv[3] == "--distribution" else "NOT RUN",
              stapled_notarization="PASS" if sys.argv[3] == "--distribution" else "NOT RUN",
              launch_services="PASS" if sys.argv[4] == "--launch" else "NOT RUN")
Path(sys.argv[2]).write_text(json.dumps(report, indent=2) + "\n", encoding="utf8")
PY
