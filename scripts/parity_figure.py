# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = ["matplotlib==3.10.8"]
# ///
"""Plot the fixed-seed integration runs in findings/params.md."""
from pathlib import Path

from paper_figures import Figure, SERVERS

FINDINGS = Path(__file__).resolve().parents[1] / 'findings'


def observations():
    table = (FINDINGS / 'params.md').read_text().split('| Revision |', 1)[1].split('\n\n', 1)[0]
    for line in table.splitlines()[2:]:
        _, _, matched, percent, different, outside, _ = line.replace(',', '').split('|')
        total = int(matched) + int(different)
        # The corpus grew from 2,501 to 3,544 cases on December 24.
        assert total in (2501, 3544) and 0 <= int(outside) <= int(different)
        rate = 100 * int(matched) / total
        assert percent.strip() == f'{rate:.2f}%'
        yield rate, int(outside), int(matched), total


def render():
    rates, outside, *_ = zip(*observations())
    x = range(1, len(rates) + 1)
    fig = Figure(figsize=(6.4, 2.15))
    left, right = fig.subplots(1, 2)
    fig.subplots_adjust(left=.06, right=.99, top=.85, bottom=.21, wspace=.21)
    for ax in (left, right):
        ax.set_xticks(x)
        ax.set_xlabel('Integration run', labelpad=3)
        ax.grid(axis='y', color='#dedede', lw=.5)
        ax.set_axisbelow(True)
        ax.set_xlim(.4, len(rates) + .6)
    left.set_title('(a)  Matching responses (%)', size=9)
    left.set_ylim(0, 100)
    left.set_yticks(range(0, 101, 20))
    left.plot(x, rates, color=SERVERS['Jelly']['color'], lw=1.3, marker='o',
              markersize=3.8, markeredgecolor='black', markeredgewidth=.45)
    for i in (0, -1):
        left.annotate(f'{rates[i]:.2f}%', (x[i], rates[i]), xytext=(0, -11 if i == 0 else 5),
                      textcoords='offset points', ha='left' if i == 0 else 'right', size=7)
    right.set_title('(b)  Differences outside the allowlist', size=9)
    right.set_yscale('log')
    right.set_ylim(10, max(outside) * 2.4)
    right.set_yticks([10, 100, 1000], labels=['10', '100', '1,000'])
    right.minorticks_off()
    right.bar(x, outside, width=.68, edgecolor='black', lw=.5, **SERVERS['Jellyfin'])
    for i, count in zip(x, outside):
        # Zero has no bar on a logarithmic scale.
        right.text(i, max(count, 10) * 1.12, f'{count:,}', ha='center', size=6.7)
    fig.savefig(FINDINGS / 'parity.png')


if __name__ == '__main__':
    render()
