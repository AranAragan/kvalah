"""Topology invariants for non-publishing verification workflows."""
from pathlib import Path
import json
ROOT = Path(__file__).resolve().parents[3]
SHA = "${{ github.event.pull_request.head.sha || github.sha }}"
def verify():
    items={}
    for name,jobs in [('ci',6),('rust01',6),('offload-native',3),('workspace-cutover',3)]:
        p=ROOT/'.github'/'workflows'/(name+'.yml')
        text=p.read_text(encoding='utf-8')
        triggers=text.split('permissions:')[0]
        assert 'pull_request:' in triggers and 'workflow_dispatch:' in triggers, name
        assert 'main' in triggers.split('push:')[1].split('pull_request:')[0],name
        assert 'branches:' not in triggers.split('pull_request:')[1].split('push:')[0],name
        assert SHA in text, name
        for checkout in text.split('uses: actions/checkout@v7')[1:]:
            params=checkout.split('\n      - ')[0]
            assert params.count('ref:') == 1, name
            assert params.count('persist-credentials: false') == 1, name
        if 'concurrency:' in text:
            assert "github.event_name != 'push'" in text and 'cancel-in-progress:' in text,name
        items[name]=jobs
    return items
if __name__=='__main__':
    print(json.dumps(verify()))
