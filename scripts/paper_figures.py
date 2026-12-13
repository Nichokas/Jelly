# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = ["matplotlib==3.10.8"]
# ///
"""Render the GitHub figures from the interactive report's HTTP samples."""
import json
from pathlib import Path

import matplotlib as mpl
from matplotlib.figure import Figure
from matplotlib.lines import Line2D

from client_report import aggregate

OUT = Path(__file__).resolve().parents[1] / 'benchmarks'
OPS = {'search': 'Title search', 'detail': 'Item details',
       'playback': 'Playback info', 'range': 'First 64 KiB'}
SERVERS = {'Jelly': ('#006a86', 'o'), 'Jellyfin': ('#b64419', 's')}
INK, MUTED, GRID = '#172637', '#485b69', '#d6dfe3'
mpl.rcParams.update({'text.color': INK, 'xtick.color': MUTED, 'ytick.color': MUTED,
                     'font.size': 12, 'axes.spines.top': False, 'axes.spines.right': False,
                     'axes.spines.left': False, 'axes.edgecolor': MUTED})


def paper(number, height, title, subtitle):
    fig = Figure(figsize=(10, height), dpi=200)
    fig.text(.045, 1-.46/height, title, family='serif', size=21, weight='bold')
    fig.text(.955, 1-.44/height, f'FIG.  {number:02}', ha='right', color=MUTED, weight='bold')
    fig.text(.045, 1-.82/height, subtitle, color=MUTED)
    for y, width in [(1-1.03/height, 1.2), (.15/height, .7)]:
        fig.add_artist(Line2D([.045, .955], [y, y], transform=fig.transFigure,
                              color=INK, lw=width))
    return fig


def latency(rows):
    fig = paper(1, 4.7, 'HTTP response time at eight clients',
                '95th percentile in milliseconds   ·   Warm loopback requests   ·   Lower is faster')
    ax = fig.add_axes([.245, .153, .47, .51])
    maximum = max(r['p95'] for r in rows.values() if r['clients'] == 8)
    ax.set(ylim=(-.5, 3.5), xlim=(0, maximum * 1.05), yticks=[])
    ax.xaxis.set_major_locator(mpl.ticker.MaxNLocator(5))
    ax.grid(axis='x', color=GRID)
    ax.tick_params(length=0, pad=8)
    trans = ax.get_yaxis_transform()
    ax.text(-.425, 3.8, 'Operation', transform=trans, weight='bold')
    ax.text(0, 3.8, 'P95 (ms)', transform=trans, weight='bold')
    for i, (server, (color, marker)) in enumerate(SERVERS.items()):
        x = 1.21 + i * .30
        ax.text(x, 3.8, server, transform=trans, ha='right', color=color, weight='bold')
        ax.plot(x - (.15 if i == 0 else .215), 3.87, marker, color=color,
                transform=trans, clip_on=False, ms=8)
    for y, op in enumerate(reversed(OPS)):
        ax.text(-.425, y, OPS[op], transform=trans, va='center', size=13)
        values = [rows[s, 8, op]['p95'] for s in SERVERS]
        ax.plot(values, [y, y], color='#99aab4', lw=2, zorder=2)
        for i, ((color, marker), value) in enumerate(zip(SERVERS.values(), values)):
            ax.plot(value, y, marker, color=color, ms=10, zorder=3)
            ax.text(1.21 + i * .30, y, f'{value:.2f}', transform=trans, ha='right',
                    va='center', family='monospace', size=14, color=color)
    fig.savefig(OUT / 'latency.png')


def throughput(rows, batches):
    fig = paper(2, 7.6, 'Throughput by client count',
                'Successful requests per second   ·   Logarithmic scale   ·   Whiskers span three rounds')
    axes = fig.subplots(2, 2, sharey=True)
    fig.subplots_adjust(left=.13, right=.95, top=.735, bottom=.14, wspace=.14, hspace=.50)
    samples = [len(b['ms']) / b['seconds'] for b in batches]
    limits = min(samples) * .75, max(samples) * 1.25
    handles = []
    for index, (ax, op) in enumerate(zip(axes.flat, OPS)):
        ax.set_title(f'({chr(97+index)})  {OPS[op]}', loc='left', family='serif',
                     weight='bold', size=14, pad=9)
        loads = [1, 4, 8]
        ax.set(yscale='log', ylim=limits, xlim=(.5, 8.5), xticks=loads)
        ax.yaxis.set_major_locator(mpl.ticker.LogLocator(subs=(1, 5)))
        ax.yaxis.set_major_formatter(mpl.ticker.StrMethodFormatter('{x:,.0f}'))
        ax.minorticks_off()
        ax.tick_params(length=0, pad=6)
        ax.grid(axis='y', color=GRID)
        for server, (color, marker) in SERVERS.items():
            rates = [rows[server, n, op]['rate'] for n in loads]
            for n in loads:
                runs = [len(b['ms']) / b['seconds'] for b in batches
                        if (b['server'], b['clients'], b['operation']) == (server, n, op)]
                ax.vlines(n, min(runs), max(runs), color=color, lw=1.5)
                ax.plot([n, n], [min(runs), max(runs)], '_', color=color, ms=12)
            line, = ax.plot(loads, rates, color=color, marker=marker, ms=7,
                            ls='-' if server == 'Jelly' else '--', lw=2, label=server)
            if index == 0:
                handles.append(line)
    fig.legend(handles=handles, loc='upper center', bbox_to_anchor=(.5, .868),
               frameon=False, ncol=2, fontsize=13)
    fig.text(.54, .05, 'Concurrent clients', ha='center', weight='bold')
    fig.savefig(OUT / 'throughput.png')


if __name__ == '__main__':
    data = json.loads((OUT / 'clients.json').read_text())
    rows = {(r['server'], r['clients'], r['op']): r for r in aggregate(data)['rows']}
    latency(rows)
    throughput(rows, data['rows'])
