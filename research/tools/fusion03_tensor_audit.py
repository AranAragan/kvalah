"""Read-only audit of Kvalah Fusion-03 tensor files. Requires numpy."""
import argparse
import hashlib
import json
import math
import os
import struct
from pathlib import Path
import numpy as np


def sha256_file(path):
    digest = hashlib.sha256()
    with path.open('rb') as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b''):
            digest.update(chunk)
    return digest.hexdigest()


def load_file(root, digest, schema):
    if len(digest) != 64 or any(c not in '0123456789abcdef' for c in digest):
        raise ValueError('Invalid digest')
    path = root / digest
    if sha256_file(path) != digest:
        raise ValueError('SHA256 mismatch: ' + digest)
    with path.open('rb') as f:
        n = struct.unpack('<Q', f.read(8))[0]
        if not 0 < n <= 16 * 1024 * 1024:
            raise ValueError('Invalid header length')
        header = json.loads(f.read(n))
        data = f.read()
    header.pop('__metadata__', None)
    if set(header) != set(schema):
        raise ValueError('Tensor schema mismatch: ' + digest)
    arrays = {}
    ranges = []
    for key, tensor in header.items():
        start, end = tensor['data_offsets']
        shape = schema[key]['shape']
        if (tensor['dtype'] != 'F32' or tensor['shape'] != shape or
                not 0 <= start <= end <= len(data) or end-start != 4*math.prod(shape)):
            raise ValueError('Invalid tensor: ' + key)
        ranges.append((start, end))
        x = np.frombuffer(data, dtype='<f4', count=math.prod(shape), offset=start)
        if not np.isfinite(x).all():
            raise ValueError('Nonfinite tensor: ' + key)
        arrays[key] = x
    pos = 0
    for start, end in sorted(ranges):
        if start != pos:
            raise ValueError('Invalid tensor offsets: ' + digest)
        pos = end
    if pos != len(data):
        raise ValueError('Unexpected trailing data: ' + digest)
    return arrays


def norm(x):
    return float(np.linalg.norm(x.astype(np.float64)))


def audit(data, root):
    spec = json.loads(data['expert'][0]['spec'])
    schema = {t['name']: t for t in spec['tensors']}
    checkpoints = sorted(data['checkpoints'], key=lambda c: c['version'])
    validations = {r['version']: json.loads(r['metrics']) for r in data['validation']}
    report = {'run': data['run'][0]['id'], 'verified_files': [], 'rounds': [], 'errors': []}
    verified = set()
    def read(digest, subset):
        result = load_file(root, digest, subset)
        verified.add(digest)
        return result
    try:
        parent = read(checkpoints[0]['hash'], schema)
        for previous, current in zip(checkpoints, checkpoints[1:]):
            r = current['version'] - 1
            child = read(current['hash'], schema)
            contributors = {}
            updates = []
            for lease in data['leases']:
                if lease['round'] != r or lease['state'] != 'committed':
                    continue
                m = json.loads(lease['manifest'])['manifest']
                result = json.loads(lease['result'])
                if m['parent'] != previous['hash'] or result['parent'] != previous['hash'] or result['checkpoint'] != current['hash']:
                    raise ValueError('Parent/checkpoint mismatch in round ' + str(r))
                mask = m['parameter_mask']
                if set(mask) != set(result['parameter_mask']):
                    raise ValueError('Mask mismatch')
                if len(set(mask)) != len(mask) or any(not schema[k]['trainable'] for k in mask):
                    raise ValueError('Invalid mask')
                payload = read(result['sha256'], {k: schema[k] for k in mask})
                for k, a in payload.items():
                    if k in contributors:
                        raise ValueError('Expected disjoint masks; overlap: ' + k)
                    contributors[k] = (a, lease['device'], result['sha256'])
                updates.append({'device': lease['device'], 'sha256': result['sha256'], 'mask': mask,
                                'delta_l2': math.sqrt(sum(norm(a.astype(np.float64)-parent[k])**2 for k,a in payload.items()))})
            tensors = []
            for k, orig in parent.items():
                source = contributors[k][0] if k in contributors else orig
                got = child[k]
                delta = got.astype(np.float64) - orig
                err = got.astype(np.float64) - source
                exact = got.tobytes() == source.tobytes()
                # One contributor per tensor: JS reducer multiplies/divides in F64,
                # then rounds to F32. Bit-level comparison detects any discrepancy.
                tensors.append({'name': k, 'matches_expected_bytes': exact,
                                'max_abs_error': float(np.max(np.abs(err))),
                                'parent_l2': norm(orig), 'checkpoint_l2': norm(got),
                                'delta_l2': norm(delta), 'delta_max_abs': float(np.max(np.abs(delta))),
                                'source_update': contributors[k][2] if k in contributors else None})
            report['rounds'].append({'round': r, 'version': current['version'], 'checkpoint': current['hash'],
                                     'validation': validations.get(current['version']), 'updates': updates,
                                     'all_tensors_covered': set(contributors) == set(schema),
                                     'all_tensors_match': all(t['matches_expected_bytes'] for t in tensors), 'tensors': tensors})
            print('Round', r, 'exact:', report['rounds'][-1]['all_tensors_match'])
            parent = child
    except Exception as e:
        report['errors'].append(f'{type(e).__name__}: {e}')
    report['verified_files'] = sorted(verified)
    report['pass'] = (not report['errors'] and len(report['rounds']) == len(checkpoints)-1 == 5 and
                      all(r['all_tensors_match'] and r['all_tensors_covered'] for r in report['rounds']))
    return report


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--audit', type=Path, required=True)
    parser.add_argument('--weights', type=Path, required=True)
    parser.add_argument('--out', type=Path, required=True)
    args = parser.parse_args()
    report = audit(json.loads(args.audit.read_text(encoding='utf-8-sig')), args.weights)
    args.out.write_text(json.dumps(report, indent=2, allow_nan=False), encoding='utf-8')
    print('PASS:', report['pass'], '| files:', len(report['verified_files']), '| output:', args.out)
    if report['errors']:
        print(report['errors'])

    if not report['pass']:
        raise SystemExit(1)
