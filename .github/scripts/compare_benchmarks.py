#!/usr/bin/env python3
import json
import math
import sys

def load(path):
    with open(path, encoding='utf-8') as f:
        rows = json.load(f)['benchmarks']
    if not rows:
        raise ValueError(f'{path} has no measurements')
    results = {}
    for row in rows:
        name, mean = row['name'], row['mean_ms']
        if not isinstance(name, str) or not name.strip() or name in results:
            raise ValueError(f'{path} contains an invalid or duplicate benchmark name {name!r}')
        if type(mean) not in (float, int) or not math.isfinite(mean) or mean <= 0:
            raise ValueError(f'{path} contains an invalid mean for {name}')
        results[name] = mean
    return results

def main():
    if len(sys.argv) != 3:
        print('Usage: compare_benchmarks.py <baseline.json> <current.json>')
        return 2
    baseline_path, current_path = sys.argv[1], sys.argv[2]
    try:
        baseline = load(baseline_path)
        current = load(current_path)
    except (OSError, ValueError, TypeError, KeyError, OverflowError) as exc:
        print(f'Cannot compare measurements. {exc}', file=sys.stderr)
        return 2
    missing = baseline.keys() - current.keys()
    if missing:
        print(f'Missing benchmarks {sorted(missing)}', file=sys.stderr)
        return 2
    regression = False
    for name, cur in sorted(current.items()):
        base = baseline.get(name)
        if base and base > 0:
            pct = ((cur - base) / base) * 100
            status = 'REGRESSION' if pct > 50 else ('improved' if pct < -5 else 'ok')
            if status == 'REGRESSION':
                regression = True
            print(f'{name:30s} base={base:8.2f}ms now={cur:8.2f}ms {pct:+.1f}% [{status}]')
        else:
            print(f'{name:30s} new benchmark now={cur:.2f}ms')

    if regression:
        print('\nWARNING: Performance regression detected (>50% slower)')
        print('Review the benchmarks above before merging.')
        return 1
    else:
        print('\nAll benchmarks within acceptable range.')
        return 0

if __name__ == '__main__':
    sys.exit(main())
