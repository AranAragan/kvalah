#!/bin/bash
set -euo pipefail
umask 077

here=$(cd "$(dirname "$0")" && pwd -P)
if [[ "$(id -un)" != "kvalahqa" || "$(/usr/bin/stat -f %u /dev/console)" != "$(id -u)" || "$(id -u)" == 0 ]]; then
    printf '%s\n' 'Войдите локально в стандартную тестовую учётную запись kvalahqa и запустите этот файл из Finder.'
    exit 3
fi
[[ "$here" == /Users/Shared/Kvalah-RC24.* ]]
[[ -f "$here/runtime/qa.py" && -f "$here/runtime/QAUI.swift" && -f "$here/candidate.zip" ]]
[[ -d "$here/receipts" && ! -L "$here/receipts" ]]
code="$HOME/Library/Application Support/Kvalah QA code"
if [[ ! -d "$code" ]]; then
    /bin/mkdir -m 700 "$code"
fi
[[ ! -L "$code" && "$(/usr/bin/stat -f %u "$code")" == "$(id -u)" ]]
for name in qa.py QAUI.swift; do
    if [[ -f "$code/$name" ]]; then
        /usr/bin/cmp -s "$here/runtime/$name" "$code/$name" || {
            printf '%s\n' 'Existing QA Runner source differs from the prepared kit.'
            exit 4
        }
    else
        /usr/bin/install -m 600 "$here/runtime/$name" "$code/$name"
    fi
done
expected=$(cat "$here/artifact.sha256")
[[ "$expected" =~ ^[0-9a-f]{64}$ ]]
exec /usr/bin/python3 "$code/qa.py" bootstrap --archive "$here/candidate.zip" --sha256 "$expected" --export-receipts "$here/receipts"
