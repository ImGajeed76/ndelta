#!/usr/bin/env python3
"""Generate reproducible light and dark chart PNGs for ndelta's docs.

All 4 charts in docs/ (8 PNGs total: 4 light/dark pairs) are rendered
deterministically with crisp axes, direct bar value labels, reference lines
(1.0 = default / 1.0 = tie), and compact file sizes.

Usage:
    python3 docs/scripts/generate_charts.py
    python3 docs/scripts/generate_charts.py --check
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import sys
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt
import numpy as np
from PIL import Image

REPO_ROOT = Path(__file__).resolve().parents[2]
OUT_DIR = REPO_ROOT / "docs" / "assets" / "charts"
LOCK_FILE = OUT_DIR / "charts.lock.json"

THEMES = {
    "light": {
        "bg": "#f6f8fa",
        "panel": "#f6f8fa",
        "border": "#d0d7de",
        "grid": "#d8dee4",
        "text": "#24292f",
        "muted": "#57606a",
        "ref_line": "#6e7781",
        "ref_bg": "#eaeef2",
        "bar_orange": "#e06c1f",
        "bar_blue": "#2b6cb0",
        "bar_teal": "#0f766e",
        "bar_slate": "#64748b",
        "bar_highlight": "#c2410c",
    },
    "dark": {
        "bg": "#16181d",
        "panel": "#16181d",
        "border": "#2b303b",
        "grid": "#262b36",
        "text": "#e6edf3",
        "muted": "#8b949e",
        "ref_line": "#7d8590",
        "ref_bg": "#21262d",
        "bar_orange": "#f97316",
        "bar_blue": "#60a5fa",
        "bar_teal": "#2dd4bf",
        "bar_slate": "#94a3b8",
        "bar_highlight": "#fb923c",
    },
}

plt.rcParams.update(
    {
        "font.family": "DejaVu Sans",
        "axes.unicode_minus": False,
        "svg.hashsalt": "ndelta-charts-v1",
    }
)


def fig_to_optimized_png(fig: plt.Figure, target_width: int = 1280) -> bytes:
    """Render figure to deterministic, small, sharp RGBA/indexed PNG bytes."""
    buf = io.BytesIO()
    fig.savefig(
        buf,
        format="png",
        dpi=200,
        facecolor=fig.get_facecolor(),
        edgecolor="none",
    )
    plt.close(fig)
    buf.seek(0)
    im = Image.open(buf).convert("RGBA")
    if im.width != target_width:
        target_height = round(im.height * (target_width / im.width))
        im = im.resize((target_width, target_height), Image.Resampling.LANCZOS)
    # Quantize cleanly to 128-color palette for tiny ~20-40 KiB crisp chart PNGs
    quant = im.convert("RGB").quantize(colors=128, method=Image.Quantize.MEDIANCUT, dither=Image.Dither.NONE)
    out = io.BytesIO()
    quant.save(out, format="PNG", optimize=True)
    return out.getvalue()


def style_axes(ax: plt.Axes, t: dict[str, str], horizontal_grid: bool = True) -> None:
    ax.set_facecolor(t["panel"])
    ax.spines["top"].set_visible(False)
    ax.spines["right"].set_visible(False)
    ax.spines["left"].set_color(t["border"])
    ax.spines["bottom"].set_color(t["border"])
    ax.spines["left"].set_linewidth(0.9)
    ax.spines["bottom"].set_linewidth(0.9)
    ax.tick_params(colors=t["text"], labelsize=9.5, length=0, pad=6)
    axis = "y" if horizontal_grid else "x"
    ax.grid(axis=axis, color=t["grid"], linewidth=0.8, linestyle="-", zorder=0)
    ax.set_axisbelow(True)


def render_level_chart(
    theme: str,
    title: str,
    subtitle: str,
    levels: list[str],
    sizes: list[float],
    decodes: list[float],
    xlim: tuple[float, float],
    ylim: tuple[float, float],
    xticks: list[float],
    yticks: list[float],
    offsets: list[tuple[float, float, str, str, bool]],
) -> bytes:
    """2D Pareto trade-off curve: decode time (x) vs delta size (y), lower-left is better."""
    t = THEMES[theme]
    fig, ax = plt.subplots(figsize=(6.4, 3.65), facecolor=t["bg"])
    fig.subplots_adjust(left=0.12, right=0.96, top=0.78, bottom=0.16)
    ax.set_facecolor(t["panel"])
    ax.spines["top"].set_visible(False)
    ax.spines["right"].set_visible(False)
    ax.spines["left"].set_color(t["border"])
    ax.spines["bottom"].set_color(t["border"])
    ax.spines["left"].set_linewidth(0.9)
    ax.spines["bottom"].set_linewidth(0.9)
    ax.grid(True, color=t["grid"], linewidth=0.8, linestyle="-", zorder=0)
    ax.set_axisbelow(True)

    # Crosshair at default (-3): (1.0, 1.0)
    ax.axvline(1.0, color=t["ref_line"], linestyle="--", linewidth=1.0, alpha=0.8, zorder=1)
    ax.axhline(1.0, color=t["ref_line"], linestyle="--", linewidth=1.0, alpha=0.8, zorder=1)

    # Subtle "better" cue in lower-left corner
    ax.text(
        xlim[0] + (xlim[1] - xlim[0]) * 0.025,
        ylim[0] + (ylim[1] - ylim[0]) * 0.055,
        "smaller & faster",
        fontsize=8.2,
        fontstyle="italic",
        color=t["bar_teal"],
        ha="left",
        va="bottom",
        zorder=2,
    )

    # Trade-off curve connecting -0 through -6
    ax.plot(
        decodes,
        sizes,
        color=t["bar_orange"],
        linewidth=2.2,
        zorder=3,
    )

    # Plot points: emphasize -3 (default) with blue ring
    for lvl, dx, sy, (ox, oy, ha, va, leader) in zip(levels, decodes, sizes, offsets):
        is_def = lvl == "-3"
        ax.scatter(
            [dx],
            [sy],
            s=95 if is_def else 56,
            color=t["bar_blue"] if is_def else t["bar_orange"],
            edgecolors=t["bg"],
            linewidths=1.8 if is_def else 1.3,
            zorder=5 if is_def else 4,
        )
        label = "-3 (default)" if is_def else lvl
        ann_kwargs: dict = {
            "xy": (dx, sy),
            "xytext": (ox, oy),
            "textcoords": "offset points",
            "ha": ha,
            "va": va,
            "fontsize": 9.0 if is_def else 8.8,
            "fontweight": "bold",
            "color": t["bar_blue"] if is_def else t["text"],
            "bbox": {"facecolor": t["panel"], "edgecolor": "none", "alpha": 0.9, "pad": 1.2},
            "zorder": 6,
        }
        if leader:
            ann_kwargs["arrowprops"] = {
                "arrowstyle": "-",
                "color": t["muted"],
                "lw": 0.9,
                "shrinkA": 2,
                "shrinkB": 5,
            }
        ax.annotate(label, **ann_kwargs)

    ax.set_xlim(*xlim)
    ax.set_ylim(*ylim)
    ax.set_xticks(xticks)
    ax.set_xticklabels([f"{v:.1f}x" for v in xticks], fontsize=8.6, color=t["muted"])
    ax.set_yticks(yticks)
    ax.set_yticklabels([f"{v:.1f}x" for v in yticks], fontsize=8.6, color=t["muted"])
    ax.tick_params(length=0, pad=6)

    ax.set_xlabel("Decode time relative to -3  (lower = faster)", fontsize=9.0, color=t["muted"], labelpad=6)
    ax.set_ylabel("Delta size relative to -3\n(lower = smaller)", fontsize=9.0, color=t["muted"], labelpad=6)

    fig.text(0.035, 0.925, title, fontsize=11.3, fontweight="bold", color=t["text"])
    fig.text(0.035, 0.855, subtitle, fontsize=8.4, color=t["muted"])

    return fig_to_optimized_png(fig)


def render_benchmarks_chart(theme: str) -> bytes:
    t = THEMES[theme]
    groups = [
        "Data (368)",
        "Documents (320)",
        "Source code (1,068)",
        "Fonts (148)",
        "Images (364)",
        "Linux x64 exec (66)",
        "Windows x64 exec (63)",
        "Arch packages (144)",
    ]
    l1 = [1.18, 1.18, 1.18, 1.32, 1.05, 0.99, 1.14, 1.00]
    l3 = [0.91, 1.00, 1.00, 0.94, 0.80, 0.81, 0.92, 1.00]
    l5 = [0.79, 0.90, 0.87, 0.79, 0.47, 0.80, 0.92, 1.00]

    # Top-to-bottom order
    groups = groups[::-1]
    l1, l3, l5 = l1[::-1], l3[::-1], l5[::-1]

    fig, ax = plt.subplots(figsize=(6.4, 4.95), facecolor=t["bg"])
    fig.subplots_adjust(left=0.285, right=0.955, top=0.825, bottom=0.105)
    style_axes(ax, t, horizontal_grid=False)

    y = np.arange(len(groups))
    h = 0.25

    b1 = ax.barh(y + h, l1, height=h, color=t["bar_slate"], label="Level 1", zorder=3)
    b3 = ax.barh(y, l3, height=h, color=t["bar_blue"], label="Level 3", zorder=3)
    b5 = ax.barh(y - h, l5, height=h, color=t["bar_orange"], label="Level 5", zorder=3)

    ax.axvline(1.0, color=t["ref_line"], linestyle="--", linewidth=1.15, zorder=2)
    ax.text(
        1.015,
        len(groups) - 0.48,
        "1.00 = tie",
        color=t["muted"],
        fontsize=8.2,
        ha="left",
        va="bottom",
        zorder=5,
    )

    for bars, vals, bold in ((b1, l1, False), (b3, l3, False), (b5, l5, True)):
        for bar, val in zip(bars, vals):
            ax.text(
                val + 0.018,
                bar.get_y() + bar.get_height() / 2,
                f"{val:.2f}",
                va="center",
                ha="left",
                fontsize=7.4,
                fontweight="semibold" if bold else "normal",
                color=t["text"] if bold else t["muted"],
                bbox={"facecolor": t["panel"], "edgecolor": "none", "pad": 0.4},
                zorder=5,
            )

    ax.set_yticks(y)
    ax.set_yticklabels(groups, fontsize=8.8, color=t["text"])
    ax.set_xlim(0, 1.50)
    xticks = [0.0, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5]
    ax.set_xticks(xticks)
    ax.set_xticklabels([f"{v:.2f}" for v in xticks], fontsize=8.5, color=t["muted"])

    fig.text(
        0.03,
        0.945,
        "Delta size ratio vs. smallest competitor (Milestone 16)",
        fontsize=11.0,
        fontweight="bold",
        color=t["text"],
    )
    fig.text(
        0.03,
        0.895,
        "Geometric mean ratio c per group (lower is better; < 1.00 beats every tested competitor)",
        fontsize=8.2,
        color=t["muted"],
    )

    leg = ax.legend(
        loc="upper right",
        bbox_to_anchor=(1.0, 1.105),
        ncol=3,
        frameon=False,
        fontsize=8.5,
        handlelength=1.1,
        columnspacing=1.2,
    )
    for txt in leg.get_texts():
        txt.set_color(t["text"])

    return fig_to_optimized_png(fig)


def render_decoder_size_chart(theme: str) -> bytes:
    t = THEMES[theme]
    configs = [
        "Core (no_std + alloc, native)",
        "Core + std (native)",
        "All format features (wasm32, no_std)",
        "Defaults (native)",
    ][::-1]
    sizes = [0.42, 0.52, 0.87, 1.08][::-1]
    extra = ["", "", " (0.37 MB gz)", ""][::-1]
    colors = [t["bar_teal"], t["bar_blue"], t["bar_slate"], t["bar_orange"]][::-1]

    fig, ax = plt.subplots(figsize=(6.4, 2.55), facecolor=t["bg"])
    fig.subplots_adjust(left=0.41, right=0.955, top=0.75, bottom=0.19)
    style_axes(ax, t, horizontal_grid=False)

    y = np.arange(len(configs))
    bars = ax.barh(y, sizes, height=0.56, color=colors, zorder=3)

    for bar, val, note in zip(bars, sizes, extra):
        ax.text(
            val + 0.025,
            bar.get_y() + bar.get_height() / 2,
            f"{val:.2f} MB{note}",
            va="center",
            ha="left",
            fontsize=8.8,
            fontweight="semibold",
            color=t["text"],
            zorder=5,
        )

    ax.set_yticks(y)
    ax.set_yticklabels(configs, fontsize=8.8, color=t["text"])
    ax.set_xlim(0, 1.56)
    xticks = [0.0, 0.25, 0.5, 0.75, 1.0, 1.25]
    ax.set_xticks(xticks)
    ax.set_xticklabels([f"{v:.2f} MB" for v in xticks], fontsize=8.3, color=t["muted"])

    fig.text(
        0.03,
        0.90,
        "Compiled decoder binary size (lower is better)",
        fontsize=11.0,
        fontweight="bold",
        color=t["text"],
    )
    fig.text(
        0.03,
        0.815,
        "Stripped LTO opt-level=3 builds minus empty binary; linker drops unused encoder code",
        fontsize=8.2,
        color=t["muted"],
    )

    return fig_to_optimized_png(fig)


def build_all() -> dict[str, bytes]:
    out: dict[str, bytes] = {}
    levels = ["-0", "-1", "-2", "-3", "-4", "-5", "-6"]
    for theme in ("light", "dark"):
        out[f"levels-source-{theme}.png"] = render_level_chart(
            theme=theme,
            title="Source code: size vs. decode time across levels",
            subtitle="Median ratios across 209 held-out pairs relative to -3 (lower-left is better)",
            levels=levels,
            sizes=[1.62, 1.17, 1.01, 1.00, 0.96, 0.94, 0.90],
            decodes=[0.72, 0.94, 0.96, 1.00, 1.27, 1.90, 3.93],
            xlim=(0.45, 4.25),
            ylim=(0.76, 1.76),
            xticks=[0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0],
            yticks=[0.8, 1.0, 1.2, 1.4, 1.6],
            offsets=[
                (10, 0, "left", "center", False),      # -0
                (10, 4, "left", "bottom", False),      # -1
                (-22, 6, "right", "center", True),     # -2
                (18, 16, "left", "bottom", True),      # -3
                (0, -14, "center", "top", False),      # -4
                (0, 10, "center", "bottom", False),    # -5
                (0, 10, "center", "bottom", False),    # -6
            ],
        )
        out[f"levels-exec-{theme}.png"] = render_level_chart(
            theme=theme,
            title="Executables: size vs. decode time across levels",
            subtitle="Median ratios across 33 held-out pairs relative to -3 (lower-left is better)",
            levels=levels,
            sizes=[2.59, 1.39, 1.22, 1.00, 0.94, 0.92, 0.92],
            decodes=[0.15, 0.26, 0.31, 1.00, 1.02, 1.37, 2.31],
            xlim=(0.0, 2.60),
            ylim=(0.66, 2.82),
            xticks=[0.0, 0.5, 1.0, 1.5, 2.0, 2.5],
            yticks=[1.0, 1.5, 2.0, 2.5],
            offsets=[
                (10, 0, "left", "center", False),      # -0
                (10, 6, "left", "bottom", False),      # -1
                (10, -10, "left", "top", False),       # -2
                (0, 16, "center", "bottom", True),     # -3
                (-12, -16, "right", "top", True),      # -4
                (0, 11, "center", "bottom", False),    # -5
                (0, 11, "center", "bottom", False),    # -6
            ],
        )
        out[f"benchmarks-ratios-{theme}.png"] = render_benchmarks_chart(theme)
        out[f"decoder-size-{theme}.png"] = render_decoder_size_chart(theme)
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description="Generate or verify ndelta docs chart PNGs.")
    parser.add_argument("--check", action="store_true", help="Verify PNGs and lock file are up to date.")
    args = parser.parse_args()

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    rendered = build_all()
    hashes = {name: hashlib.sha256(data).hexdigest() for name, data in sorted(rendered.items())}

    if args.check:
        if not LOCK_FILE.exists():
            print(f"missing {LOCK_FILE}", file=sys.stderr)
            return 1
        saved = json.loads(LOCK_FILE.read_text(encoding="utf-8"))
        if saved != hashes:
            print("charts.lock.json is out of date; run generate_charts.py", file=sys.stderr)
            return 1
        for name, digest in hashes.items():
            path = OUT_DIR / name
            if not path.exists():
                print(f"missing {path}", file=sys.stderr)
                return 1
            actual = hashlib.sha256(path.read_bytes()).hexdigest()
            if actual != digest:
                print(f"stale PNG {path}; run generate_charts.py", file=sys.stderr)
                return 1
        print(f"All {len(rendered)} chart PNGs ({len(rendered)//2} light/dark pairs) are up to date.")
        return 0

    for name, data in sorted(rendered.items()):
        path = OUT_DIR / name
        path.write_bytes(data)
        with Image.open(io.BytesIO(data)) as im:
            print(f"rendered {name:<34} {im.width}x{im.height:<6} {len(data) / 1024:5.1f} KiB")
    LOCK_FILE.write_text(json.dumps(hashes, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
