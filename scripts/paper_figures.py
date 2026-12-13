# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = ["matplotlib==3.10.8"]
# ///
"""Render the GitHub figures from the interactive report's HTTP samples."""
import json
import math
from pathlib import Path

import matplotlib as mpl
from matplotlib.figure import Figure
from matplotlib.ticker import FixedLocator, FuncFormatter, NullLocator

from client_report import aggregate

OUT = Path(__file__).resolve().parents[1] / 'benchmarks'
OPS = {'search': 'Title\nsearch', 'detail': 'Item\ndetails',
       'playback': 'Playback\ninfo', 'range': 'First\n64 KiB'}
LOADS = [1, 4, 8]
SERVERS = {'Jelly': dict(color='#3b7dc4', hatch=None),
           'Jellyfin': dict(color='#e8bc2c', hatch='////')}
WIDTH = .36
mpl.rcParams.update({
    'font.family': 'serif', 'font.serif': ['STIXGeneral', 'DejaVu Serif'],
    'mathtext.fontset': 'stix', 'font.size': 8, 'axes.linewidth': .7,
    'axes.spines.top': False, 'axes.spines.right': False,
    'xtick.major.size': 0, 'ytick.major.size': 2.5, 'ytick.major.width': .6,
    'xtick.major.pad': 3, 'ytick.major.pad': 2, 'hatch.linewidth': .5,
    'legend.fontsize': 7, 'savefig.dpi': 260,
})


def percentile(ms, q):
    ms = sorted(ms)
    return ms[math.ceil(q * len(ms) / 100) - 1]


def number(value):
    if value >= 1000:
        return f'{value / 1000:#.3g}k'
    return f'{value:.0f}' if value >= 100 else f'{value:#.3g}'


def panels(rows, batches, key, spread, ylabel, limits, ticks):
    """Three side-by-side panels, one per client count, sharing a log axis."""
    fig = Figure(figsize=(6.4, 2.45))
    axes = fig.subplots(1, 3, sharey=True)
    fig.subplots_adjust(left=.088, right=.995, top=.9, bottom=.2, wspace=.06)
    for ax, clients in zip(axes, LOADS):
        ax.set_title(f'{clients} client' + ('s' if clients > 1 else ''), size=9, pad=3)
        ax.set(yscale='log', ylim=limits, xlim=(-.55, len(OPS) - .45))
        ax.set_xticks(range(len(OPS)), OPS.values(), size=7.5, linespacing=.95)
        ax.yaxis.set_major_locator(FixedLocator(ticks))
        ax.yaxis.set_major_formatter(FuncFormatter(lambda v, _: f'{v:,g}'))
        ax.yaxis.set_minor_locator(NullLocator())
        ax.grid(axis='y', color='#e3e3e3', lw=.5)
        ax.set_axisbelow(True)
        for side, (server, style) in zip((-1, 1), SERVERS.items()):
            for x, op in enumerate(OPS):
                value = rows[server, clients, op][key]
                runs = [spread(b) for b in batches
                        if (b['server'], b['clients'], b['operation']) == (server, clients, op)]
                xpos = x + side * WIDTH / 2
                ax.bar(xpos, value - limits[0], WIDTH, bottom=limits[0], color=style['color'],
                       hatch=style['hatch'], edgecolor='black', lw=.5,
                       label=server if x == 0 else None)
                low, high = min(runs + [value]), max(runs + [value])
                ax.errorbar(xpos, value, [[value - low], [high - value]],
                            fmt='none', ecolor='black', elinewidth=.6, capsize=1.6,
                            capthick=.6)
                ax.text(xpos, high * 1.22, number(value), rotation=90,
                        ha='center', va='bottom', size=6.3)
    axes[0].set_ylabel(ylabel, size=8)
    axes[0].legend(loc='upper left', frameon=False, handlelength=1.6, handleheight=.8,
                   borderaxespad=.2, labelspacing=.25)
    return fig


def latency(rows, batches):
    fig = panels(rows, batches, 'p95', lambda b: percentile(b['ms'], 95),
                 'P95 latency (ms, log)', (.1, 400), [.1, 1, 10, 100])
    fig.savefig(OUT / 'latency.png')


def throughput(rows, batches):
    fig = panels(rows, batches, 'rate', lambda b: len(b['ms']) / b['seconds'],
                 'Requests per second (log)', (10, 80_000), [10, 100, 1_000, 10_000])
    fig.savefig(OUT / 'throughput.png')


if __name__ == '__main__':
    data = json.loads((OUT / 'clients.json').read_text())
    rows = {(r['server'], r['clients'], r['op']): r for r in aggregate(data)['rows']}
    latency(rows, data['rows'])
    throughput(rows, data['rows'])
