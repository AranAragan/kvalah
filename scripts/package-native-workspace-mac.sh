#!/usr/bin/env bash
set -euo pipefail
umask 077

# Arguments identify release-profile binaries already built from one source export.
if [[ $# != 6 || "$(uname -s)" != Darwin || "$(uname -m)" != arm64 ]]; then
  echo "Usage on Apple Silicon: $0 <source> <ui> <service> <build-source.json> <third-party> <new-output-dir>" >&2
  exit 2
fi
source_root=$1
ui=$2
service=$3
provenance=$4
notices=$5
output=$6
mode=${KVALAH_DISTRIBUTION_MODE:-candidate}
identity=-
bundle_id=org.kvalah.workspace.preview
if [[ "$mode" == stable ]]; then
  : "${KVALAH_MAC_STABLE_BUNDLE_ID:?Approved production bundle identifier is required}"
  bundle_id=$KVALAH_MAC_STABLE_BUNDLE_ID
  [[ "$bundle_id" =~ ^[A-Za-z0-9][A-Za-z0-9-]*(\.[A-Za-z0-9][A-Za-z0-9-]*)+$ && "$bundle_id" != *.preview ]]
  : "${KVALAH_DEVELOPER_ID:?Developer ID Application identity is required}"
  : "${KVALAH_NOTARY_PROFILE:?A configured notarytool keychain profile is required}"
  [[ "$KVALAH_DEVELOPER_ID" == "Developer ID Application:"* ]]
  identity=$KVALAH_DEVELOPER_ID
elif [[ "$mode" != candidate ]]; then
  exit 2
fi

[[ -d "$notices" && -s "$provenance" ]]
python=${KVALAH_PACKAGE_PYTHON:-python3}
build=$("$python" -c 'import json,sys; v=json.load(open(sys.argv[1],encoding="utf-8")); assert v["version"]=="0.10.0"; n=v["build"]; assert type(n) is int and n>0; print(n)' "$provenance")
mkdir "$output"
audit_inputs=("$ui" "$service")
for binary in "$ui" "$service"; do
  for symbols in "$binary.dSYM"/Contents/Resources/DWARF/*; do
    if [[ -f "$symbols" ]]; then audit_inputs+=("$symbols"); fi
  done
done
"$python" "$source_root/scripts/audit-native-workspace-binaries.py" \
  --stage pre-sign --report "$output/macos-binary-hygiene-pre-sign.json" "${audit_inputs[@]}"
bundle="$output/Kvalah Workspace.app"
executable="$bundle/Contents/MacOS"
resources="$bundle/Contents/Resources"
mkdir -p "$executable" "$resources/public"
install -m 755 "$ui" "$executable/Kvalah"
install -m 755 "$service" "$executable/kvalah-desktop"
/usr/bin/ditto "$source_root/public/i18n" "$resources/public/i18n"
/usr/bin/ditto "$notices" "$resources/third-party"
install -m 644 "$source_root/LICENSE" "$resources/LICENSE"
mkdir -p "$resources/historical-licenses/kvalah"
install -m 644 "$source_root/LICENSE-MIT" "$resources/historical-licenses/kvalah/LICENSE-MIT"
install -m 644 "$provenance" "$resources/build-source.json"
install -m 644 "$output/macos-binary-hygiene-pre-sign.json" "$resources/BINARY-HYGIENE-PRE-SIGN.json"
printf '{"version":"0.10.0","channel":"%s","runtime":"rust_workspace"}\n' "$mode" >"$resources/package.json"
cat >"$bundle/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>Kvalah</string>
<key>CFBundleIdentifier</key><string>$bundle_id</string>
<key>CFBundleName</key><string>Kvalah Workspace</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>0.10.0</string>
<key>CFBundleVersion</key><string>$build</string>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST

sign() {
  if [[ "$mode" == stable ]]; then
    /usr/bin/codesign --options runtime --timestamp --sign "$identity" "$1"
  else
    /usr/bin/codesign --options runtime --sign - "$1"
  fi
}
sign "$executable/kvalah-desktop"
sign "$bundle"
/usr/bin/codesign --verify --deep --strict --verbose=2 "$bundle"

if [[ "$mode" == stable ]]; then
  /usr/bin/ditto -c -k --keepParent "$bundle" "$output/notarization-input.zip"
  /usr/bin/xcrun notarytool submit "$output/notarization-input.zip" --keychain-profile "$KVALAH_NOTARY_PROFILE" --wait --output-format json >"$output/notarization.json"
  [[ "$(/usr/bin/plutil -extract status raw -o - "$output/notarization.json")" == Accepted ]]
  /usr/bin/xcrun stapler staple "$bundle"
fi

archive="$output/kvalah-0.10.0-$mode-mac-arm64.zip"
/usr/bin/ditto -c -k --keepParent "$bundle" "$archive"
mkdir "$output/verified"
/usr/bin/ditto -x -k "$archive" "$output/verified"
verified="$output/verified/Kvalah Workspace.app"
/usr/bin/plutil -lint "$verified/Contents/Info.plist"
[[ "$(/usr/bin/plutil -extract CFBundleExecutable raw -o - "$verified/Contents/Info.plist")" == Kvalah ]]
[[ "$(/usr/bin/plutil -extract CFBundleIdentifier raw -o - "$verified/Contents/Info.plist")" == "$bundle_id" ]]
[[ "$(/usr/bin/plutil -extract CFBundleVersion raw -o - "$verified/Contents/Info.plist")" == "$build" ]]
for binary in Kvalah kvalah-desktop; do
  file="$verified/Contents/MacOS/$binary"
  [[ -x "$file" && "$(/usr/bin/lipo -archs "$file")" == arm64 ]]
  /usr/bin/cmp "$bundle/Contents/MacOS/$binary" "$file"
  metadata=$(/usr/bin/codesign -d --verbose=4 "$file" 2>&1)
  [[ "$metadata" == *runtime* ]]
done
/usr/bin/cmp "$source_root/LICENSE" "$verified/Contents/Resources/LICENSE"
/usr/bin/cmp "$source_root/LICENSE-MIT" "$verified/Contents/Resources/historical-licenses/kvalah/LICENSE-MIT"
/usr/bin/codesign --verify --deep --strict --verbose=2 "$verified"
if [[ "$mode" == stable ]]; then
  /usr/bin/xcrun stapler validate "$verified"
  /usr/sbin/spctl --assess --type execute --verbose=2 "$verified"
elif /usr/sbin/spctl --assess --type execute --verbose=2 "$verified"; then
  echo "gatekeeper=accepted_in_local_candidate_policy"
else
  echo "gatekeeper=rejected_ad_hoc_candidate"
fi
"$python" "$source_root/scripts/audit-native-workspace-binaries.py" \
  --stage signed-archive --archive "$archive" --report "$output/macos-binary-hygiene.json" \
  "$verified/Contents/MacOS/Kvalah" "$verified/Contents/MacOS/kvalah-desktop"
/usr/bin/shasum -a 256 "$archive" "$verified/Contents/MacOS/Kvalah" "$verified/Contents/MacOS/kvalah-desktop"
