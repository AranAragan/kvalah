"""Evaluate the preregistered thresholds from raw, matched B09 observations."""
import argparse
from collections import Counter, defaultdict
import json
import math
from pathlib import Path
import random
import statistics


def quantile(values, p):
    return sorted(values)[math.ceil(len(values) * p) - 1]


def summary(raw, gate):
    rows = raw['rows']
    assert rows and [row['pair'] for row in rows] == list(range(len(rows)))
    assert all(row['order'] == (['node', 'rust'] if i % 2 == 0 else ['rust', 'node'])
               for i, row in enumerate(rows))
    assert all(row['node'][key] == row['rust'][key] for row in rows
               for key in ('effects', 'calls', 'approvals', 'provider_calls'))
    distributions, phases = {}, {}
    for mode in ('node', 'rust'):
        side = [row[mode] for row in rows]
        distributions[mode] = {}
        for metric in side[0]['metrics']:
            values = [row['metrics'][metric] for row in side if row['metrics'][metric] is not None]
            distributions[mode][metric] = (dict(median=statistics.median(values), p95=quantile(values, .95),
                                                  p99=quantile(values, .99), observed=len(values)) if values else None)
        by_phase = defaultdict(list)
        for row in side:
            summed = Counter()
            for name, micros in row['intervals_us']:
                summed[name] += micros
            for name, micros in summed.items():
                by_phase[name].append(micros / 1000)
        phases[mode] = {name: {'median_ms': statistics.median(values), 'observed': len(values)}
                        for name, values in by_phase.items()}
    enough = (len(rows) >= gate['planned_pairs'][raw['stratum']] and
              len({row['rust']['group'] for row in rows}) >= gate['minimum_independent_process_restarts'] and
              len({row['node']['group'] for row in rows}) >= gate['minimum_independent_process_restarts'])
    verdicts = {}
    for label, field, p in [('first_meaningful_event_p95', 'first_meaningful_event_ms', .95),
                            ('completion_p95', 'completion_ms', .95), ('completion_p99', 'completion_ms', .99)]:
        limit = gate['ratios_rust_to_node'][label]
        node = [row['node']['metrics'][field] for row in rows]
        rust = [row['rust']['metrics'][field] for row in rows]
        observed = quantile(rust, p) / quantile(node, p)
        randomizer = random.Random(709)
        ratios = []
        for _ in range(10_000):
            sampled = randomizer.choices(range(len(rows)), k=len(rows))
            ratios.append(quantile([rust[i] for i in sampled], p) / quantile([node[i] for i in sampled], p))
        lo, hi = quantile(ratios, .025), quantile(ratios, .975)
        status = 'INCONCLUSIVE'
        if enough and hi <= limit:
            status = 'PASS'
        elif enough and lo > limit:
            status = 'FAIL'
        verdicts[label] = {'p_ratio': observed, 'ci95_ratio': [lo, hi], 'limit': limit, 'status': status}
    verdict = ('FAIL' if any(result['status'] == 'FAIL' for result in verdicts.values())
               else 'PASS' if all(result['status'] == 'PASS' for result in verdicts.values()) else 'INCONCLUSIVE')
    return {'stratum': raw['stratum'], 'pairs': len(rows), 'revision': raw['revision'], 'status': verdict,
            'thresholds': verdicts, 'metrics': distributions, 'profile_intervals': phases,
            'unobserved_or_inapplicable': {
                'per_request_sqlite': 'NOT_APPLICABLE_TO_AGENT_CHAT_STORE',
                'per_request_inventory_scan': 'NOT_APPLICABLE_TO_CHAT_ROUTE',
                'filesystem_syscalls_and_scheduler_detail': 'NOT_MEASURED_SEPARATELY',
                'provider_connection_reuse': 'NOT_MEASURED_DIRECTLY'
            }}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output', type=Path)
    parser.add_argument('raw', nargs='+', type=Path)
    args = parser.parse_args()
    gate = json.loads(Path(__file__).with_name('strict-completion-gates.json').read_text())['performance']
    results = [summary(json.loads(path.read_text()), gate) for path in args.raw]
    args.output.write_text(json.dumps({'strata': results}, indent=2) + '\n', encoding='utf-8')
    for item in results:
        print(item['stratum'], item['pairs'], item['status'], item['thresholds'])


if __name__ == '__main__':
    main()
