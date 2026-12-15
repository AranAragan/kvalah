"""Validate actual receipts. Missing steps, mismatched binaries or old heads cannot be green."""
import hashlib
import json
from pathlib import Path
import sys


def require(test, why):
    if not test:
        raise ValueError(why)


def close(directory, revision):
    files = {}
    checks = {}
    for name in ['shared-load', 'shared-sdk', 'delegation-sdk']:
        data = (directory / (name + '.json')).read_bytes()
        files[name] = hashlib.sha256(data).hexdigest()
        item = json.loads(data)
        require(item['status'] == 'PASS' and item['source'] == revision, name)
        checks[name] = item
    load = checks['shared-load']
    require(load['parallel'] == 10 and load['rounds'] == 8 and
            len(load['latencyMs']) == 80 and not load['errors'], 'mixed load receipt')
    for field in ('mcpSha256','desktopSha256'):
        require(len(load[field]) == 64 and all(x[field] == load[field] for x in checks.values()), field)
    http = checks['delegation-sdk']['checks']
    ipc = checks['shared-sdk']['checks']
    for case in [http, ipc]:
        require(case['verificationV2'] is True and case['nodeDifferential']['direct'] is True, 'verification')
        require(case['cancellation']['providerDisconnected'] and case['cancellation']['unknownOwnerFenced'], 'cancellation')
    require(http['proofRegression']['gate']['thresholdPassed'] is True, 'quality')
    for key in ['ipcAuthenticationAndScope','ipcRejectedMalformedIncompleteAndReplay',
                'ipcDeviceLeaseOwnership','ipcDoubleReleaseDenied','ipcSafeDraftCache',
                'ipcRestartRetainsFenceAndRotatesAuthority','ipcOverlongFrameRejected']:
        require(ipc.get(key), key)
    uid = ipc['ipcCrossUser']
    if sys.platform != 'win32':
        require(uid['status']=='PASS' and uid['code']=='EACCES' and uid['distinctPrincipal'] is True,'different UID')
    require((directory/'source-sha.txt').read_text(encoding='utf8').strip()==revision,'rev')
    return {'schema':1,'status':'PASS','source':revision,'requests':len(load['latencyMs']),
            'receipts':files,'osPrincipal':uid,'scope':'mandatory software contracts only'}


if __name__ == '__main__':
    directory = Path(sys.argv[1])
    receipt = close(directory,sys.argv[2])
    (directory/'mandatory-contracts.json').write_text(json.dumps(receipt,indent=2)+'\n',encoding='utf8')
    print(json.dumps(receipt))
