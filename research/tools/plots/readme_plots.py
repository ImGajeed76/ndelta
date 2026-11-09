#!/usr/bin/env python3
"""The README's comparison plots: delta size against encode and decode time, per pair.

Usage: readme_plots.py DATA_DIR OUT_DIR "milestone N" [--png]

DATA_DIR holds a milestone's merged-*.jsonl (bigcorpus/bench.py rows of every tool on the
held-out pairs: fair*, everyday*, exec*, packages*). Per pair, each tool's size is divided by
the smallest any tool made and its time by the fastest; a dot is a tool's median of those
ratios over the pairs it finished (a tool that finished under 90% of a panel's pairs is left
out). ndelta's levels are one line; the other tools are grey, and a dashed line joins those
no other tool beats on both axes. Writes light and dark SVGs for GitHub's <picture>.
"""
import collections
import glob
import json
import math
import os
import statistics as st
import sys

import matplotlib
matplotlib.use('Agg')
import matplotlib.pyplot as plt  # noqa: E402
from matplotlib.ticker import FixedLocator, FuncFormatter  # noqa: E402

plt.rcParams['svg.fonttype'] = 'path'
plt.rcParams['svg.hashsalt'] = 'ndelta'  # stable ids, so unchanged plots stay unchanged in git
PREVIEW = '--png' in sys.argv

THEMES = {
    'light': dict(ink='#0b0b0b', ink2='#52514e', muted='#8a8984', grid='#e4e3df', nd='#2a78d6', other='#9a9993', page='#ffffff'),
    'dark': dict(ink='#f0efec', ink2='#c3c2b7', muted='#8f8e86', grid='#33332f', nd='#3987e5', other='#85847c', page='#0d1117'),
}
TICKS = [1, 1.1, 1.2, 1.5, 2, 3, 5, 7, 10, 15, 20, 30, 50, 70, 100, 200, 500, 1000]
COARSE = {1, 2, 5, 10, 20, 50, 100, 200, 500, 1000}
GROUPS = [('source', 'Source code'), ('document', 'Documents'), ('data', 'Data'), ('font', 'Fonts'),
          ('image', 'Images'), ('elf-x64', 'Linux x64 executables'), ('pe-x64', 'Windows x64 executables'),
          ('package', 'Arch packages')]
NAMES = {'brotli -q11 -D': 'brotli -11', 'brotli -q9 -D': 'brotli -9', 'brotli -q5 -D': 'brotli -5',
         'zstd -19 --patch-from': 'zstd -19', 'zstd -9 --patch-from': 'zstd -9', 'zstd -3 --patch-from': 'zstd -3',
         'zstd -19 --patch-from, recompressed': 'zstd -19, unpacked', 'zucchini + xz -9e': 'Zucchini + xz',
         'hdiffz': 'HDiffPatch', 'xdelta3 -9 -S lzma': 'xdelta3 -9 lzma', 'xdelta3 -1': 'xdelta3 -1',
         'xdelta3': 'xdelta3', 'gdelta + zstd': 'gdelta + zstd', 'gdelta': 'gdelta', 'xpatch': 'xpatch',
         'bsdiff': 'bsdiff'}


def load(data_dir):
    """{group: {pair: {tool: (size, encode s, decode s)}}} from every set's merged rows."""
    pairs = collections.defaultdict(lambda: collections.defaultdict(dict))
    for path in sorted(glob.glob(os.path.join(data_dir, 'merged-*.jsonl'))):
        if any(k in os.path.basename(path) for k in ('chains', 'hist')):
            continue  # histories have their own table
        for line in open(path):
            r = json.loads(line)
            group = r['case'].split('/')[0]
            if '(1 core)' in r['tool'] or 'enc' not in r or not r.get('verified', True):
                continue
            pairs[group][(path, r['case'], r['base'], r['new'])][r['tool']] = (
                max(r['delta'], 1), st.median(r['enc']), st.median(r['dec']))
    return pairs


def medians(pairs, idx):
    """{tool: (median time ratio, median size ratio, pairs)} over the given pairs."""
    ratios = collections.defaultdict(lambda: ([], []))
    for v in pairs.values():
        smin = min(x[0] for x in v.values())
        tmin = min(x[idx] for x in v.values())
        for t, x in v.items():
            ratios[t][0].append(x[idx] / tmin)
            ratios[t][1].append(x[0] / smin)
    return {t: (st.median(a), st.median(b), len(a)) for t, (a, b) in ratios.items() if len(a) >= 0.9 * len(pairs)}


def place_labels(ax, items, theme):
    """Puts each label next to its dot where it hits no other label or dot."""
    fig = ax.figure
    fig.canvas.draw()
    rend = fig.canvas.get_renderer()
    taken = []
    for (x, y, *_rest) in items:
        px, py = ax.transData.transform((x, y))
        taken.append((px - 5, py - 5, px + 5, py + 5))
    ax_box = ax.get_window_extent(rend)
    offsets = [(7, 3, 'left', 'bottom'), (7, -3, 'left', 'top'), (-7, 3, 'right', 'bottom'), (-7, -3, 'right', 'top'),
               (0, 8, 'center', 'bottom'), (0, -8, 'center', 'top'), (6, 6, 'left', 'bottom'), (6, -6, 'left', 'top'),
               (-6, 6, 'right', 'bottom'), (-6, -6, 'right', 'top')]
    for x, y, text, color, bold in items:
        best = None
        for scale in (1, 2, 3.2, 4.6, 6.5, 9, 12):
            for dx, dy, ha, va in offsets:
                t = ax.annotate(text, (x, y), xytext=(dx * scale, dy * scale), textcoords='offset points', ha=ha, va=va,
                                fontsize=8.5, color=color, fontweight='bold' if bold else 'normal', zorder=6)
                b = t.get_window_extent(rend)
                box = (b.x0 - 1, b.y0 - 1, b.x1 + 1, b.y1 + 1)
                inside = ax_box.x0 <= box[0] and box[2] <= ax_box.x1 and ax_box.y0 <= box[1] and box[3] <= ax_box.y1
                clear = not any(box[0] < o[2] and o[0] < box[2] and box[1] < o[3] and o[1] < box[3] for o in taken)
                if inside and clear:
                    best = (t, box, scale)
                    break
                t.remove()
            if best:
                break
        if best is None:  # crowded: the first spot, with a leader line
            t = ax.annotate(text, (x, y), xytext=(14, 10), textcoords='offset points', fontsize=8.5, color=color,
                            fontweight='bold' if bold else 'normal', zorder=6,
                            arrowprops=dict(arrowstyle='-', color=theme['muted'], lw=0.6))
            b = t.get_window_extent(rend)
            best = (t, (b.x0, b.y0, b.x1, b.y1), 1)
        elif best[2] > 1:
            best[0].remove()
            dxy = best[0].xyann
            ax.annotate(text, (x, y), xytext=dxy, textcoords='offset points', ha=best[0].get_ha(), va=best[0].get_va(),
                        fontsize=8.5, color=color, fontweight='bold' if bold else 'normal', zorder=6,
                        arrowprops=dict(arrowstyle='-', color=theme['muted'], lw=0.6, shrinkA=0, shrinkB=3))
        taken.append(best[1])


def panel(ax, pairs, idx, title, theme, label):
    stats = medians(pairs, idx)
    nd = sorted(t for t in stats if t.startswith('ndelta'))
    others = [t for t in stats if not t.startswith('ndelta')]
    # Other tools no other tool beats on both axes.
    front = sorted((stats[t][0], stats[t][1]) for t in others
                   if not any(stats[u][0] <= stats[t][0] and stats[u][1] <= stats[t][1] and u != t
                              and (stats[u][0], stats[u][1]) != (stats[t][0], stats[t][1]) for u in others))
    xs = [s[0] for s in stats.values()]
    ys = [s[1] for s in stats.values()]
    ax.set_xscale('log')
    ax.set_yscale('log')
    ax.set_xlim(min(xs) / 1.25, max(xs) * 1.6)
    ax.set_ylim(min(ys) / 1.08, max(ys) * 1.25)
    if len(front) > 1:
        ax.plot(*zip(*front), ls=(0, (4, 3)), color=theme['other'], lw=1.1, zorder=2)
    ax.plot([stats[t][0] for t in nd], [stats[t][1] for t in nd], '-', color=theme['nd'], lw=2, zorder=3)
    ax.scatter([stats[t][0] for t in others], [stats[t][1] for t in others], s=34, color=theme['other'], zorder=4,
               edgecolors='none')
    ax.scatter([stats[t][0] for t in nd], [stats[t][1] for t in nd], s=44, color=theme['nd'], zorder=5,
               edgecolors='none')
    items = [(stats[t][0], stats[t][1], t.replace('ndelta ', 'ndelta ' if t == nd[0] else ''), theme['nd'], True)
             for t in nd]
    items += [(stats[t][0], stats[t][1], NAMES.get(t, t), theme['ink2'], False) for t in others]
    ax.set_title(title, fontsize=11, color=theme['ink'], loc='left')
    ax.set_xlabel(f'{label} time ÷ fastest tool on the pair', fontsize=9, color=theme['ink2'])
    ax.set_ylabel('delta size ÷ smallest tool on the pair', fontsize=9, color=theme['ink2'])
    ax.grid(True, which='major', color=theme['grid'], lw=0.6)
    ax.grid(True, which='minor', color=theme['grid'], lw=0.3)
    ax.set_axisbelow(True)
    for s in ax.spines.values():
        s.set_color(theme['grid'])
    ax.tick_params(colors=theme['ink2'], which='both', labelsize=8.5)
    fmt = FuncFormatter(lambda v, _: f'{v:g}')
    for axis, (lo, hi) in ((ax.xaxis, ax.get_xlim()), (ax.yaxis, ax.get_ylim())):
        ticks = [t for t in TICKS if lo <= t <= hi]
        if len(ticks) > 9:
            ticks = [t for t in ticks if t in COARSE]
        span = math.log(hi / lo)
        kept = []
        for t in ticks:  # no two tick labels closer than 7% of the axis
            if not kept or math.log(t / kept[-1]) >= 0.07 * span:
                kept.append(t)
        ticks = kept
        axis.set_major_locator(FixedLocator(ticks))
        axis.set_major_formatter(fmt)
        axis.set_minor_formatter(FuncFormatter(lambda v, _: ''))
    ax.set_facecolor('none')
    return items


def figure(panels, ncols, size, out, theme):
    fig, axes = plt.subplots((len(panels) + ncols - 1) // ncols, ncols, figsize=size, squeeze=False)
    fig.patch.set_alpha(0)
    pending = []
    for ax, (pairs, idx, title, label) in zip(axes.flat, panels):
        pending.append((ax, panel(ax, pairs, idx, title, theme, label)))
    for ax in axes.flat[len(panels):]:
        ax.axis('off')
    fig.tight_layout()
    for ax, items in pending:
        place_labels(ax, items, theme)
    fig.savefig(out, transparent=True, metadata={'Date': None})
    if PREVIEW:  # a PNG on GitHub's page colour, to look at without an SVG viewer
        fig.patch.set_alpha(1)
        fig.savefig(out[:-4] + '.png', dpi=80, facecolor=theme['page'])
    plt.close(fig)


def main():
    data_dir, out_dir, name = sys.argv[1:4]
    os.makedirs(out_dir, exist_ok=True)
    pairs = load(data_dir)
    every = {k: v for g, _ in GROUPS for k, v in pairs.get(g, {}).items()}
    for mode, theme in THEMES.items():
        figure([(every, 2, f'Decode, all {len(every):,} held-out pairs ({name})', 'decode'),
                (every, 1, f'Encode, all {len(every):,} held-out pairs ({name})', 'encode')],
               2, (13, 5.6), os.path.join(out_dir, f'overall-{mode}.svg'), theme)
        for idx, label in ((2, 'decode'), (1, 'encode')):
            figure([(pairs[g], idx, f'{title} ({len(pairs[g]):,} pairs)', label) for g, title in GROUPS if g in pairs],
                   2, (13, 21), os.path.join(out_dir, f'groups-{label}-{mode}.svg'), theme)
    print('wrote', out_dir)


if __name__ == '__main__':
    main()
