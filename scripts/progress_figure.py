# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = ["matplotlib==3.10.8"]
# ///
"""Plot how far Jelly is from Jellyfin 12.4: what is done and what remains, per measure."""
from pathlib import Path

from paper_figures import Figure, SERVERS
from parity_figure import observations

FINDINGS = Path(__file__).resolve().parents[1] / 'findings'

# (label, done, total, source). Totals come from the latest verified runs.
MEASURES = [
    ('API operations', 364, 364),
    ('Web scenarios', 45, 45),
    ('Client replays', 5, 5),
]


def render():
    runs = list(observations())
    rates = [run[0] for run in runs]
    matched, total = runs[-1][2:]
    measures = MEASURES + [('Matching answers', matched, total)]
    fig = Figure(figsize=(7.2, 1.9))
    left, right = fig.subplots(1, 2, width_ratios=[1.35, 1])
    fig.subplots_adjust(left=.13, right=.99, top=.86, bottom=.2, wspace=.42)

    y = range(len(measures))[::-1]
    for row, (label, done, total) in zip(y, measures):
        share = 100 * done / total
        left.barh(row, share, height=.56, edgecolor='black', lw=.5, color=SERVERS['Jelly']['color'])
        left.barh(row, 100 - share, left=share, height=.56, edgecolor='black', lw=.5,
                  color='white', hatch='////')
        left.text(101.5, row, f'{done:,}/{total:,}', va='center', size=7)
    left.set_yticks(list(y), labels=[label for label, *_ in measures], size=8)
    left.set_xlim(0, 100)
    left.set_xticks(range(0, 101, 25))
    left.set_title('(a)  Done (%)', size=9)
    left.spines['right'].set_visible(False)

    x = range(1, len(rates) + 1)
    right.plot(x, rates, color=SERVERS['Jelly']['color'], lw=1.3, marker='o', markersize=3.4,
               markeredgecolor='black', markeredgewidth=.45)
    right.axhline(100, color='black', lw=.6, ls='--')
    right.set_ylim(0, 108)
    right.set_yticks(range(0, 101, 20))
    right.set_xticks(x[::3])
    right.set_xlabel('Run', labelpad=2)
    right.set_title('(b)  Matching answers (%)', size=9)
    right.grid(axis='y', color='#dedede', lw=.5)
    right.set_axisbelow(True)
    right.annotate(f'{rates[-1]:.2f}%', (x[-1], rates[-1]), xytext=(0, -12),
                   textcoords='offset points', ha='right', size=7)
    fig.savefig(FINDINGS / 'progress.png')


if __name__ == '__main__':
    render()
