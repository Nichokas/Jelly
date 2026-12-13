"""Render the measured loopback batches as a standalone interactive report."""
import json
import math
import sys
from pathlib import Path


def aggregate(data):
    output = []
    rows = data['rows']
    for server in ['Jelly', 'Jellyfin']:
        for clients in [1, 4, 8]:
            for op in ['search', 'detail', 'playback', 'range']:
                group = [r for r in rows if (r['server'], r['clients'], r['operation']) == (server, clients, op)]
                assert sorted(r['round'] for r in group) == [1, 2, 3]
                ms = sorted(v for r in group for v in r['ms'])
                assert all(math.isfinite(v) and v >= 0 for v in ms)
                rate = len(ms) / sum(r['seconds'] for r in group)
                output.append(dict(server=server, clients=clients, op=op, count=len(ms),
                                   errors=sum(r['errors'] for r in group), rate=round(rate, 2),
                                   **{f'p{q}': round(ms[math.ceil(q * len(ms) / 100) - 1], 3)
                                      if ms else None for q in (50, 95, 99)}))
    return {'movies': int(data['movies']), 'rows': output}


if __name__ == '__main__':
    template = Path(__file__).with_name('client_report.html').read_text()
    sys.stdout.write(template.replace('__DATA__', json.dumps(aggregate(json.loads(Path(sys.argv[1]).read_text())))))
