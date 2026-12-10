#!/usr/bin/env bash
# Run signing modes in the Mac owner's Terminal. Check mode performs only the local technical audit.
set -euo pipefail
umask 077

if [[ "$#" != 6 || ( "$1" != check && "$1" != test-sign && "$1" != stage ) ]]; then
  printf '%s\n' 'Usage: owner-sign-native-workspace-mac.sh check|test-sign|stage <commit> <tree> <ZIP> <SHA-256> <new-output-dir>' >&2
  exit 2
fi
mode=$1
commit=$2
tree=$3
candidate=$4
digest=$5
output=$6
scripts=$(cd "$(dirname "$0")" && pwd -P)
repo=$(cd "$scripts/.." && pwd -P)
python=${KVALAH_PACKAGE_PYTHON:-python3}

[[ "$commit" =~ ^[a-f0-9]{40}$ && "$tree" =~ ^[a-f0-9]{40}$ && "$digest" =~ ^[a-f0-9]{64}$ ]] || {
  printf '%s\n' 'The approved commit, tree and ZIP digest must be complete lowercase hashes.' >&2
  exit 2
}
[[ "$candidate" == /* && "$output" == /* && -f "$candidate" && ! -L "$candidate" && ! -e "$output" && ! -L "$output" ]] || {
  printf '%s\n' 'Use the absolute path to the verified ZIP and a new absolute output directory.' >&2
  exit 2
}
actual_commit=$(git -C "$repo" rev-parse HEAD)
actual_tree=$(git -C "$repo" rev-parse 'HEAD^{tree}')
dirty=$(GIT_OPTIONAL_LOCKS=0 git -C "$repo" status --porcelain --untracked-files=no)
if [[ "$actual_commit" != "$commit" || "$actual_tree" != "$tree" || -n "$dirty" ]]; then
  printf '%s\n' 'Signing scripts must run from the clean, exact approved commit and tree.' >&2
  exit 2
fi

# Audit the exact local bytes before inspecting an identity or contacting Apple.
if [[ "$mode" == check ]]; then
  mkdir "$output"
  "$python" "$scripts/audit-native-workspace-package.py" "$candidate" --target mac-arm64 \
    --expected-sha256 "$digest" --expected-commit "$commit" --expected-tree "$tree" \
    --gate technical-package --report "$output/unsigned-input.json"
  exit
fi

if [[ "$(uname -s)" != Darwin || "$(uname -m)" != arm64 || ! -t 0 || ! -t 1 ||
      -n "${SSH_CONNECTION:-}${SSH_TTY:-}" ||
      "$(/usr/bin/stat -f '%Su' /dev/console)" != "$(id -un)" ]]; then
  printf '%s\n' 'BLOCKED_EXTERNAL_SIGNING: open Terminal in the macOS owner session.' >&2
  exit 3
fi
[[ "${KVALAH_NOTARY_PROFILE:-}" == kvalah-notary ]] || {
  printf '%s\n' 'Use the existing kvalah-notary profile.' >&2
  exit 2
}
export KVALAH_MAC_STABLE_BUNDLE_ID=org.kvalah.workspace
export KVALAH_MAC_CANDIDATE_COMMIT="$commit" KVALAH_MAC_CANDIDATE_TREE="$tree"
exec /bin/bash "$scripts/sign-native-workspace-mac.sh" "$mode" "$candidate" "$digest" "$output"
