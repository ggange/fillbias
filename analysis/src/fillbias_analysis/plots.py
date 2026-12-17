"""README charts: static PNGs on a white background.

Colour: one fixed hue per fill model, in a fixed order, so a model is the same colour in every
chart. The palette is a validated categorical set (adjacent-pair colour-vision-deficiency
separation >= 11.8 dE, normal vision >= 20.5 dE). Four of the five hues sit below 3:1 contrast on
white, so model identity is never carried by colour alone: every chart has a legend or
direct labels, and the results table carries the numbers.
"""

from __future__ import annotations

from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt  # noqa: E402
import numpy as np  # noqa: E402

MODEL_ORDER = ["touch", "queue-ahead", "queue-prop", "queue-behind", "through"]
COLORS = dict(zip(MODEL_ORDER, ["#257de0", "#f47230", "#00b894", "#f2a600", "#ee7fac"]))
TEXT = "#191919"
TEXT2 = "#666666"
GRID = "#e6e6e6"

plt.rcParams.update(
    {
        "figure.facecolor": "white",
        "axes.facecolor": "white",
        "axes.edgecolor": GRID,
        "axes.linewidth": 1.0,
        "axes.labelcolor": TEXT2,
        "axes.titlecolor": TEXT,
        "axes.titlesize": 11,
        "axes.titleweight": "bold",
        "axes.titlelocation": "left",
        "axes.grid": True,
        "grid.color": GRID,
        "grid.linewidth": 1.0,
        "axes.spines.top": False,
        "axes.spines.right": False,
        "xtick.color": TEXT2,
        "ytick.color": TEXT2,
        "xtick.major.size": 0,
        "ytick.major.size": 0,
        "font.size": 9.5,
        "legend.frameon": False,
        "legend.labelcolor": TEXT,
        "lines.linewidth": 2.0,
        "lines.solid_capstyle": "round",
        "lines.solid_joinstyle": "round",
        "savefig.dpi": 160,
        "savefig.bbox": "tight",
    }
)


def _ref_line(ax, x=None, y=None, label=""):
    kw = dict(color=TEXT2, lw=1.5, ls=(0, (6, 4)), zorder=1)
    if x is not None:
        ax.axvline(x, **kw)
        if label:
            ax.annotate(label, (x, 1.0), xycoords=("data", "axes fraction"), xytext=(4, -2),
                        textcoords="offset points", va="top", color=TEXT2, fontsize=8.5)
    else:
        ax.axhline(y, **kw)
        if label:
            ax.annotate(label, (1.0, y), xycoords=("axes fraction", "data"), xytext=(-2, 4),
                        textcoords="offset points", ha="right", color=TEXT2, fontsize=8.5)


def _dot_ci(ax, y, est, color):
    ax.plot([est.lo, est.hi], [y, y], color=color, lw=2, zorder=2)
    ax.plot(est.point, y, "o", ms=8, color=color, mec="white", mew=2, zorder=3)


def ratio_panels(panels: dict[str, dict[str, object]], reference: str, title: str, path: Path) -> None:
    """One panel per results set: each model's filled quantity / reference, with 95% CI."""
    n = len(panels)
    ncol = min(n, 3)
    nrow = -(-n // ncol)
    fig, axes = plt.subplots(nrow, ncol, figsize=(3.3 * ncol + 1.2, 2.6 * nrow + 0.4),
                             sharey=True, sharex=True, squeeze=False)
    axes = axes.ravel()
    for ax in axes[n:]:
        ax.set_visible(False)
    for ax, (set_name, ests) in zip(axes, panels.items()):
        models = [m for m in MODEL_ORDER if m in ests]
        for k, m in enumerate(models):
            _dot_ci(ax, k, ests[m], COLORS[m])
            e = ests[m]
            right = e.point >= 1.0  # keep the label off the reference line
            ax.annotate(f"{e.point:.2f}", (e.hi if right else e.lo, k), xytext=(5 if right else -5, 0),
                        textcoords="offset points", va="center", ha="left" if right else "right",
                        color=TEXT, fontsize=8.5)
        _ref_line(ax, x=1.0)
        ax.set_yticks(range(len(models)), models)
        ax.invert_yaxis()
        ax.set_title(set_name, fontsize=10, color=TEXT2, fontweight="normal")
        ax.grid(axis="y", visible=False)
        ax.margins(x=0.18)
    for ax in axes[(nrow - 1) * ncol:n]:
        ax.set_xlabel(f"filled quantity / {reference}  (95% CI)")
    fig.suptitle(title, x=0.01, ha="left", fontsize=11, fontweight="bold", color=TEXT)
    fig.tight_layout()
    fig.savefig(path)
    plt.close(fig)


def markout_curve(horizons_s: list[float], ests: dict[str, list[object]], title: str, path: Path) -> None:
    """Quantity-weighted markout vs horizon per model, CI as a 10% wash."""
    fig, ax = plt.subplots(figsize=(6.4, 3.6))
    x = np.array(horizons_s)
    models = [m for m in MODEL_ORDER if m in ests]
    for m in models:
        es = ests[m]
        p = np.array([e.point for e in es])
        lo = np.array([e.lo for e in es])
        hi = np.array([e.hi for e in es])
        ax.fill_between(x, lo, hi, color=COLORS[m], alpha=0.10, lw=0, zorder=1)
        ax.plot(x, p, color=COLORS[m], label=m, zorder=2)
        ax.plot(x, p, "o", ms=6, color=COLORS[m], mec="white", mew=1.5, zorder=3)
    _ref_line(ax, y=0.0)
    ax.set_xscale("log")
    ax.set_xticks(x, [f"{h:g} s" for h in horizons_s])
    ax.minorticks_off()
    ax.set_xlabel("horizon after the fill")
    ax.set_ylabel("markout, bps  (+ = good for us)")
    ax.set_title(title)
    ax.legend(loc="lower left", ncols=1, fontsize=8.5, handlelength=1.4)
    fig.tight_layout()
    fig.savefig(path)
    plt.close(fig)


def pnl_inventory(t_h: np.ndarray, pnl: dict[str, np.ndarray], pos: dict[str, np.ndarray],
                  limit: float | None, title: str, path: Path) -> None:
    """Cumulative live PnL (top) and position (bottom): two panels, never one dual axis.

    The position panel shows only the two extreme models (touch, through); five overlapping
    random walks are unreadable, and the queue models lie between these two.
    """
    fig, (a1, a2) = plt.subplots(2, 1, figsize=(7.2, 4.8), sharex=True, gridspec_kw={"height_ratios": [3, 2]})
    for m in [m for m in MODEL_ORDER if m in pnl]:
        a1.plot(t_h, pnl[m], color=COLORS[m], lw=1.6, label=m)
    _ref_line(a1, y=0.0)
    a1.set_ylabel("gross PnL, USDT")
    a1.set_title(title)
    a1.legend(loc="lower left", fontsize=8.5, handlelength=1.4)
    for m in ("through", "touch"):
        if m in pos:
            a2.plot(t_h, pos[m], color=COLORS[m], lw=1.0, label=m)
    if limit:
        _ref_line(a2, y=limit, label=f"limit {limit:g}")
        _ref_line(a2, y=-limit, label=f"−{limit:g}")
    a2.set_ylabel("position, BTC")
    a2.set_xlabel("hours since first live data (gaps: book not synced)")
    a2.legend(loc="upper left", fontsize=8.5, handlelength=1.4, ncols=2, bbox_to_anchor=(0, 1.22))
    fig.tight_layout()
    fig.savefig(path)
    plt.close(fig)


def sensitivity(rows: dict[str, dict[int, object]], default_s: int, path: Path, title: str) -> None:
    """Small multiples: each statistic (own unit) against block length; the default is dark.

    Neutral greys, not a model colour: these marks are statistics, not models.
    """
    n = len(rows)
    fig, axes = plt.subplots(1, n, figsize=(3.4 * n, 2.8))
    axes = np.atleast_1d(axes)
    for ax, (label, by_len) in zip(axes, rows.items()):
        lens = sorted(by_len)
        for k, L in enumerate(lens):
            _dot_ci(ax, k, by_len[L], TEXT if L == default_s else "#9c9c9c")
        ax.set_yticks(range(len(lens)), [f"{L // 60} min (n={by_len[L].n_blocks})" for L in lens])
        ax.invert_yaxis()
        ax.grid(axis="y", visible=False)
        ax.set_title(label, fontsize=9.5, fontweight="normal", color=TEXT)
        ax.margins(x=0.15)
    axes[0].set_ylabel("bootstrap block length")
    fig.suptitle(title, x=0.01, ha="left", fontsize=11, fontweight="bold", color=TEXT)
    fig.tight_layout()
    fig.savefig(path)
    plt.close(fig)
