"""Compare two CLI binaries on regional-config-v1. Offline unless --live is explicit."""
import argparse
import json
from pathlib import Path
from statistics import median
import sys

from pilot import binary_sha256, run


SIDES = ('before', 'after')
FIELDS = ('elapsed_seconds', 'responses', 'required_json_bytes', 'input_tokens',
          'cached_input_tokens', 'output_tokens', 'cost_microusd')


def observation(report):
    m = report['metrics']
    n = m['responses']
    ok = report['exit'] == 0 and report['files_valid'] and bool(n)
    row = dict(success=ok, exit=report['exit'], files_valid=report['files_valid'],
               model=m['model'], window=m['window_tokens'], elapsed_seconds=report['elapsed_seconds'],
               responses=n, read_calls=m['read_calls'], repeated_ranges=m['repeated_ranges'],
               pauses=m['pause_reasons'], issues=m['issues'], steps=m.get('steps', []),
               gates=m.get('gate_decisions'), unkeyed=m.get('unkeyed_step_events'),
               duplicates=m.get('duplicate_step_events'))
    if 'omitted_searches_final' in m:
        row['omitted_searches_final'] = m['omitted_searches_final']
    measurements = dict(m['provider'], required_json_bytes=m['context_bytes']['required_json_bytes'])
    row['samples'] = {key: v['samples'] for key, v in measurements.items()}
    for key, v in measurements.items():
        row[key] = v['observed_sum'] if n and v['samples'] == n else None
    return row


def distribution(values):
    if not values:
        return None
    return dict(median=median(values), minimum=min(values), maximum=max(values))


def summarize(pairs):
    successes = {side: sum(pair[side]['success'] for pair in pairs) for side in SIDES}
    complete = [p for p in pairs if all(p[s]['success'] for s in SIDES)]
    settings = {(p[s]['model'], p[s]['window']) for p in complete for s in SIDES}
    comparable = len(settings) == 1 and all(model and window for model, window in settings)
    metrics = {}
    for key in FIELDS:
        rows = [p for p in complete if comparable and all(p[s][key] is not None for s in SIDES)]
        metrics[key] = dict(pairs=len(rows),
                            before=distribution([p['before'][key] for p in rows]),
                            after=distribution([p['after'][key] for p in rows]),
                            delta=distribution([p['after'][key] - p['before'][key] for p in rows]))
    return dict(successes=successes, comparable=comparable, metrics=metrics)


def compare(binaries, live, repeats=False):
    hashes = {s: binary_sha256(path) for s, path in binaries.items()}
    if hashes['before'] == hashes['after']:
        raise ValueError('Expected two different binaries')
    pairs = []
    for i in range(3 if live else 1):
        pair = {}
        for side in (SIDES if i % 2 == 0 else reversed(SIDES)):
            print(f'Pair {i+1}: {side}', file=sys.stderr, flush=True)
            report = run(binaries[side], live, repeats)
            pair[side] = observation(report)
        pairs.append(pair)
    return dict(scenario=report['scenario'], live=live, sha256=hashes, pairs=pairs, summary=summarize(pairs))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for name in SIDES:
        parser.add_argument(name, type=Path)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--repeats', action='store_true', help='Offline search batches before and after writing')
    mode.add_argument('--live', action='store_true', help='Six configured provider runs; may incur charges')
    args = parser.parse_args()
    result = compare({s: getattr(args, s).resolve() for s in SIDES}, args.live, args.repeats)
    print(json.dumps(result, indent=2))
    if not result['summary']['comparable'] or min(result['summary']['successes'].values()) < len(result['pairs']):
        raise SystemExit(1)
