from pathlib import Path
import sys
p=Path(__file__).resolve().parents[3]/'.github/workflows/offload-native.yml'
s=p.read_text(encoding='utf8')
assert 'github.head_ref' not in s and 'github.ref_name' not in s, 'Branch-specific Desktop skip'
assert 'pull_request:' in s and 'workflow_dispatch:' in s and 'push:' in s
assert 'main' in s.split('pull_request:')[0]
assert "paths:" not in s or s.count("'rust/**'") == 2
steps=s.split('      - name: Native Desktop Offload contracts and shared IPC')[1].split('      - ')[0]
assert 'if:' not in steps
for check in ['delegation-sdk.mjs','shared-sdk.json','shared-load.mjs','check-gates.py']:
    assert check in steps,check
assert 'if-no-files-found: error' in s
print('PASS: unconditional Desktop/IPC on every relevant PR, main, NS and dispatch')
