"""Topology invariants for non-publishing verification workflows."""
from pathlib import Path
import json
import re
ROOT = Path(__file__).resolve().parents[3]
SHA = "${{ github.event.pull_request.head.sha || github.sha }}"
def verify():
    items={}
    expected = {'ci': 5, 'rust01': 5, 'offload-native': 1, 'workspace-cutover': 1}
    path = ROOT / '.github' / 'workflows'
    for workflow in [*path.glob('*.y*ml'), *(ROOT/'offload'/'.github'/'workflows').glob('*.y*ml')]:
        actions = re.findall(r'(?m)^[ \t-]*uses:\s*(\S+)', workflow.read_text(encoding='utf-8'))
        assert actions, workflow
        for action in actions:
            if not action.startswith('./'):
                assert re.fullmatch(r'[\w./-]+@[a-f0-9]{40}', action), (workflow, action)
    for name,jobs in [('ci',6),('rust01',7),('offload-native',3),('workspace-cutover',3)]:
        p=ROOT/'.github'/'workflows'/(name+'.yml')
        text=p.read_text(encoding='utf-8')
        triggers=text.split('permissions:')[0]
        assert 'pull_request:' in triggers and 'workflow_dispatch:' in triggers, name
        assert 'main' in triggers.split('push:')[1].split('pull_request:')[0],name
        assert 'branches:' not in triggers.split('pull_request:')[1].split('push:')[0],name
        assert SHA in text, name
        checkouts = re.split(r'uses: actions/checkout@[0-9a-f]{40}\b', text)[1:]
        assert len(checkouts) == expected[name], name
        for checkout in checkouts:
            params=checkout.split('\n      - ')[0]
            assert params.count('ref:') == 1, name
            assert params.count('persist-credentials: false') == 1, name
        if 'concurrency:' in text:
            assert "github.event_name != 'push'" in text and 'cancel-in-progress:' in text,name
        if name == 'rust01':
            isolated = text.split('  windows-msrv:', 1)[1].split('  macos-cpu-rpc:', 1)[0]
            assert 'runs-on: windows-2025' in isolated
            for phase in ('build','test'):
                assert f'cargo +1.89.0 {phase} --workspace --locked --target-dir target/msrv' in isolated
        items[name]=jobs
    return items
if __name__=='__main__':
    print(json.dumps(verify()))
