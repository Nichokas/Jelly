# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = ["matplotlib==3.10.8"]
# ///
"""Draw the README's speed summary, for light and dark pages, from the saved samples."""
import json

import matplotlib as mpl
from matplotlib.figure import Figure

from client_report import aggregate
from paper_figures import OUT  # Also sets the paper style.

THEMES = {
    'light': dict(page='white', ink='black', Jelly='#D9581F', Jellyfin='white'),
    'dark': dict(page='#0d1117', ink='#e6edf3', Jelly='#E8743B', Jellyfin='#0d1117'),
}


def measures():
    """(title, unit, Jelly, Jellyfin)"""
    clients = {(row['server'], row['op']): row['p95']
               for row in aggregate(json.loads((OUT / 'clients.json').read_text()))['rows'] if row['clients'] == 8}
    summary = json.loads((OUT / '2026-12-24/summary.json').read_text())['summary']
    small = {(row['phase'], row['metric'], row['server']): row['median']
             for row in summary if row['size'] == 'small' and 'median' in row}

    def pair(phase, metric):
        return small[phase, metric, 'rust'], small[phase, metric, 'upstream']

    return [('Search', 'ms', clients['Jelly', 'search'], clients['Jellyfin', 'search']),
            ('Startup', 's', *pair('cold', 'restart_to_health_s')),
            ('Memory', 'MiB', *pair('idle', 'idle_anon_MiB')),
            ('CPU time', 's', *pair('warm_api', 'cgroup_cpu_s'))]


def render(name, theme):
    ink = theme['ink']
    mpl.rcParams.update({'text.color': ink, 'axes.edgecolor': ink, 'axes.labelcolor': ink,
                         'xtick.color': ink, 'ytick.color': ink, 'hatch.color': ink})
    fig = Figure(figsize=(7.2, 1.9), facecolor=theme['page'])
    axes = fig.subplots(1, 4)
    fig.subplots_adjust(left=.05, right=.995, top=.84, bottom=.12, wspace=.38)
    for ax, letter, (title, unit, jelly, jellyfin) in zip(axes, 'abcd', measures()):
        ax.set_facecolor(theme['page'])
        ax.bar([0, 1], [jelly, jellyfin], width=.62, edgecolor=ink, lw=.6,
               color=[theme['Jelly'], theme['Jellyfin']], hatch=['', '////'])
        ax.set_xticks([0, 1], labels=['Jelly', 'Jellyfin'])
        ax.set_xlim(-.55, 1.55)
        ax.set_ylim(0, jellyfin * 1.12)
        ax.locator_params(axis='y', nbins=4)
        ax.set_title(f'({letter})  {title} ({unit})', size=9)
        ratio = jellyfin / jelly
        ax.text(0, jelly + jellyfin * .05, f'{ratio:.0f}×' if ratio >= 10 else f'{ratio:.1f}×',
                ha='center', size=13)
    fig.savefig(OUT / f'showcase-{name}.png', facecolor=theme['page'])


if __name__ == '__main__':
    for name, theme in THEMES.items():
        render(name, theme)
    for title, unit, jelly, jellyfin in measures():
        print(f'{title}: {jelly:.4g} against {jellyfin:.4g} {unit}, {jellyfin / jelly:.1f}x')
