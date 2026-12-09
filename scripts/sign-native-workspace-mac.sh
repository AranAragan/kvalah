#!/usr/bin/env bash
# Run only on an owner-controlled Apple Silicon signing host.
set -euo pipefail
umask 077

scripts=$(cd "$(dirname "$0")" && pwd)
python=${KVALAH_PACKAGE_PYTHON:-python3}
identity=
block() {
  printf 'BLOCKED_EXTERNAL_SIGNING: %s\n' "$1" >&2
  exit 3
}

identity_probe() {
  [[ "$(uname -s)" == Darwin && "$(uname -m)" == arm64 ]] || block "Apple Silicon host required"
  for tool in notarytool stapler; do
    /usr/bin/xcrun --find "$tool" >/dev/null || block "Missing $tool"
  done
  local identities count approved
  identities=$(/usr/bin/security find-identity -v -p codesigning)
  count=$(printf '%s\n' "$identities" | awk '/"Developer ID Application: / {n++} END {print n+0}')
  printf 'developer_id_application_count=%s\n' "$count"
  [[ "$count" != 0 ]] || block "No valid Developer ID Application identity in the signing keychain"
  [[ "${KVALAH_MAC_TEAM_ID:-}" =~ ^[A-Z0-9]{10}$ ]] || block "Owner-approved Apple Team ID required"
  [[ "${KVALAH_DEVELOPER_ID:-}" == "Developer ID Application: "* ]] \
    && [[ "$KVALAH_DEVELOPER_ID" == *"($KVALAH_MAC_TEAM_ID)" ]] \
    || block "Approved Developer ID Application name must match the Team ID"
  identity=$(printf '%s\n' "$identities" | awk -v expected="$KVALAH_DEVELOPER_ID" \
    'index($0, "\"" expected "\"") && length($2) == 40 && $2 ~ /^[A-Fa-f0-9]+$/ {print $2}')
  [[ "$identity" =~ ^[a-fA-F0-9]{40}$ ]] || block "Approved identity must match exactly one valid certificate"
  approved=${KVALAH_MAC_CERTIFICATE_SHA1:-}
  [[ "$approved" =~ ^[a-fA-F0-9]{40}$ ]] || block "Owner-approved certificate SHA-1 is required"
  approved=$(printf '%s' "$approved" | tr '[:lower:]' '[:upper:]')
  [[ "$identity" == "$approved" ]] || block "Local identity does not match the approved certificate fingerprint"
  printf '%s\n' 'developer_id_identity_match=PASS'
}

preflight() {
  local identifier
  identity_probe
  identifier=$(printenv KVALAH_MAC_STABLE_BUNDLE_ID || true)
  [[ "$identifier" =~ ^[A-Za-z0-9][A-Za-z0-9-]*(\.[A-Za-z0-9][A-Za-z0-9-]*)+$ ]] \
    && [[ "$identifier" != org.kvalah.workspace.preview && "$identifier" != *.preview ]] \
    || block "Owner-approved production bundle identifier required"
  [[ -n "${KVALAH_NOTARY_PROFILE:-}" ]] || block "Configured notarytool keychain profile required"
  printf '%s\n' 'local_signing_configuration=PASS'
}

notary_access() {
  [[ -n "${KVALAH_NOTARY_PROFILE:-}" ]] || block "Configured notarytool keychain profile required"
  /usr/bin/xcrun notarytool history --keychain-profile "$KVALAH_NOTARY_PROFILE" --output-format json >/dev/null \
    || block "Notary Tool could not authenticate using the local profile"
  printf '%s\n' 'notary_history_access=PASS'
}

verify_signature() {
  local metadata entitlements
  /usr/bin/codesign --verify --strict -R="anchor apple generic and certificate leaf = H\"$identity\"" "$1"
  metadata=$(/usr/bin/codesign --display --verbose=4 "$1" 2>&1)
  grep -Fxq "Authority=$KVALAH_DEVELOPER_ID" <<<"$metadata"
  grep -Fxq "TeamIdentifier=$KVALAH_MAC_TEAM_ID" <<<"$metadata"
  grep -Eq '^CodeDirectory .*flags=.*\(runtime\)' <<<"$metadata"
  grep -Eq '^Timestamp=.+$' <<<"$metadata"
  entitlements=$(/usr/bin/codesign --display --entitlements :- "$1" 2>/dev/null)
  if [[ -n "$entitlements" ]]; then
    printf '%s' "$entitlements" | "$python" -c 'import plistlib,sys; raise SystemExit(bool(plistlib.load(sys.stdin.buffer)))'
  fi
  printf '%s\n' "$metadata" | grep -E '^(Identifier|Authority|TeamIdentifier|Timestamp|CDHash)='
}

sign_bundle() {
  local bundle=$1 mode=$2 item
  local inventory
  inventory=$(find "$bundle/Contents" \( -type l -o -type d \( \
    -name '*.framework' -o -name '*.app' -o -name '*.appex' -o -name '*.xpc' \
    -o -name '*.plugin' -o -name '*.bundle' \) \) -print)
  [[ -z "$inventory" ]] || { echo "Unexpected nested bundle or link. Review the signing inventory." >&2; return 2; }
  while IFS= read -r -d '' item; do
    if [[ "$(/usr/bin/file -b "$item")" != "Mach-O "* || "$item" == "$bundle/Contents/MacOS/Kvalah" ]]; then
      continue
    fi
    [[ -x "$item" && "$(/usr/bin/lipo -archs "$item")" == arm64 ]]
    if [[ "$mode" == sign ]]; then
      /usr/bin/codesign --force --options runtime --timestamp --sign "$identity" "$item"
    fi
    verify_signature "$item"
  done < <(find "$bundle/Contents" -type f -print0)
  [[ -x "$bundle/Contents/MacOS/Kvalah" && "$(/usr/bin/lipo -archs "$bundle/Contents/MacOS/Kvalah")" == arm64 ]]
  if [[ "$mode" == sign ]]; then
    /usr/bin/codesign --force --options runtime --timestamp --sign "$identity" "$bundle"
  fi
  /usr/bin/codesign --verify --deep --strict --verbose=2 "$bundle"
  verify_signature "$bundle"
  [[ "$(/usr/bin/plutil -extract CFBundleExecutable raw -o - "$bundle/Contents/Info.plist")" == Kvalah ]]
  [[ "$(/usr/bin/plutil -extract CFBundleIdentifier raw -o - "$bundle/Contents/Info.plist")" == "$KVALAH_MAC_STABLE_BUNDLE_ID" ]]
  [[ "$(/usr/bin/plutil -extract CFBundleShortVersionString raw -o - "$bundle/Contents/Info.plist")" == 0.10.0 ]]
  [[ "$(/usr/bin/plutil -extract CFBundleVersion raw -o - "$bundle/Contents/Info.plist")" == "$build" ]]
}

if [[ "$#" == 1 ]]; then
  case "$1" in
    identity) identity_probe; exit ;;
    preflight) preflight; exit ;;
    notary-access) notary_access; exit ;;
  esac
fi
if [[ "$#" != 4 || "$1" != stage || ! "$3" =~ ^[a-fA-F0-9]{64}$ ]]; then
  echo "Usage: $0 identity | preflight | notary-access | stage <approved-candidate.zip> <sha256> <new-output-dir>" >&2
  exit 2
fi
preflight
candidate=$2
output=$4
mkdir "$output"
install -m 600 "$candidate" "$output/approved-candidate.zip"
"$python" "$scripts/audit-native-workspace-package.py" "$output/approved-candidate.zip" \
  --target mac-arm64 --expected-sha256 "$3" --require-complete --report "$output/unsigned-input.json"
build=$("$python" -c 'import json,sys; print(json.load(open(sys.argv[1]))["build"])' "$output/unsigned-input.json")
notary_access

mkdir "$output/staged"
/usr/bin/ditto -x -k "$output/approved-candidate.zip" "$output/staged"
bundle="$output/staged/Kvalah Workspace.app"
/usr/bin/plutil -replace CFBundleIdentifier -string "$KVALAH_MAC_STABLE_BUNDLE_ID" "$bundle/Contents/Info.plist"
sign_bundle "$bundle" sign >"$output/codesign-staged.log" 2>&1

notary_input="$output/notarization-input.zip"
/usr/bin/ditto -c -k --keepParent "$bundle" "$notary_input"
/usr/bin/shasum -a 256 "$notary_input" >"$output/notarization-input.sha256"
/usr/bin/xcrun notarytool submit "$notary_input" --keychain-profile "$KVALAH_NOTARY_PROFILE" \
  --wait --timeout 20m --output-format json >"$output/notarization.json"
submission=$(/usr/bin/plutil -extract id raw -o - "$output/notarization.json")
/usr/bin/xcrun notarytool log "$submission" --keychain-profile "$KVALAH_NOTARY_PROFILE" "$output/notarization-log.json"
[[ "$(/usr/bin/plutil -extract status raw -o - "$output/notarization.json")" == Accepted ]]
"$python" -c 'import json,sys; report=json.load(open(sys.argv[1])); assert report["status"]=="Accepted"; assert not report.get("issues")' \
  "$output/notarization-log.json"
/usr/bin/xcrun stapler staple "$bundle"
final="$output/kvalah-0.10.0-signed-candidate-mac-arm64.zip"
/usr/bin/ditto -c -k --keepParent "$bundle" "$final"
mkdir "$output/verified"
/usr/bin/ditto -x -k "$final" "$output/verified"
verified="$output/verified/Kvalah Workspace.app"
sign_bundle "$verified" verify >"$output/codesign-final.log" 2>&1
/usr/bin/xcrun stapler validate "$verified" >"$output/stapler.log" 2>&1
/usr/sbin/spctl --status | grep -Fxq 'assessments enabled'
/usr/sbin/spctl --assess --type execute --verbose=4 "$verified" >"$output/gatekeeper.log" 2>&1
grep -Fxq 'source=Notarized Developer ID' "$output/gatekeeper.log"
"$python" "$scripts/audit-native-workspace-binaries.py" --stage signed-archive \
  --archive "$final" --report "$output/macos-binary-hygiene.json" \
  "$verified/Contents/MacOS/Kvalah" "$verified/Contents/MacOS/kvalah-desktop"
"$python" "$scripts/audit-native-workspace-package.py" "$final" --target mac-arm64 \
  --require-complete --report "$output/BUILD-MANIFEST.mac-arm64.json"
printf '%s\n' 'signed_candidate_packaged=PASS'
