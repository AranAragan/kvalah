#!/bin/bash
set -euo pipefail
umask 077

here=$(cd "$(dirname "$0")" && pwd -P)
if [[ "$(id -un)" != "kvalahqa" || "$(/usr/bin/stat -f %u /dev/console)" != "$(id -u)" ||
      "$(id -u)" == 0 || -n "${SSH_CONNECTION:-}${SSH_TTY:-}" ]]; then
    printf '%s\n' 'Войдите локально в стандартную тестовую учётную запись kvalahqa и запустите этот файл из Finder.'
    exit 3
fi
[[ "$here" == /Users/Shared/Kvalah-RC24.* ]]
if [[ -f "$here/candidate.zip" ]]; then
    kit="$here"
    archive="$kit/candidate.zip"
    manifest="$kit/artifact.sha256"
else
    kit=$(cd "$here/.." && pwd -P)
    [[ "$kit" == /Users/Shared/Kvalah-RC24.* ]]
    archive="$kit/production-rc24.zip"
    manifest="$kit/production-rc24.sha256"
fi
[[ -f "$archive" && -f "$manifest" && -d "$kit/receipts" && ! -L "$kit/receipts" ]]
[[ -f "$here/runtime/qa.py" && -f "$here/runtime/QAUI.swift" && ! -L "$here/runtime" ]]
[[ ! -w "$here" && ! -w "$here/runtime" && ! -w "$here/runtime/qa.py" && ! -w "$here/runtime/QAUI.swift" ]]
runner="$here/Kvalah QA Runner.app"
[[ -d "$runner" && ! -L "$runner" ]]
expected=$(/bin/cat "$manifest")
[[ "$expected" =~ ^[0-9a-f]{64}$ ]]
exec /usr/bin/python3 -B "$here/runtime/qa.py" bootstrap --update-runner --runner-bundle "$runner" \
    --archive "$archive" --sha256 "$expected" --export-receipts "$kit/receipts"
