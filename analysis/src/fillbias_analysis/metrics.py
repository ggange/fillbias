"""Per-run metrics and paired model comparisons, each with a block-bootstrap 95% CI.

Every metric is a ratio of block-summed columns (see `blocks`), so it is weighted the
way the strategy experiences it: per live hour for rates, per unit of filled quantity
for spreads and markouts, per unit of notional for PnL in bps.

Sign conventions (from replay): spread and markouts are in bps of the fill price,
positive = good for us. Markout_h = (mid at t+h vs our price); a negative markout
means the market moved against us after the fill (adverse selection).
Adverse selection at h = spread captured - markout_h = how much of the half-spread
the subsequent mid move took back.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Callable

import numpy as np

from .blocks import HORIZONS, Blocks
from .bootstrap import Estimate, estimate, resample_counts

Stat = Callable[[dict[str, np.ndarray]], np.ndarray]


def _div(a, b):
    with np.errstate(invalid="ignore", divide="ignore"):
        return np.asarray(a, dtype=float) / np.asarray(b, dtype=float)


@dataclass(frozen=True)
class Metric:
    key: str
    label: str
    unit: str
    stat: Callable[[dict[str, np.ndarray], int], np.ndarray]  # (totals, run index) -> value


def _ratio(num: str, den: str, scale: float = 1.0):
    return lambda t, i: scale * _div(t[num][..., i], t[den][..., i])


def _adverse(h: str):
    return lambda t, i: _div(t["q_spread"][..., i], t["q_spread_n"][..., i]) - _div(
        t[f"q_mk_{h}"][..., i], t[f"q_mk_{h}_n"][..., i]
    )


def _net_pnl_per_h(fee_bps: float):
    # Fees: fee_bps of notional, paid on every maker fill (negative = rebate).
    return lambda t, i: 3600 * _div(t["pnl"][..., i] - fee_bps * 1e-4 * t["notional"][..., i], t["live_s"][..., i])


def _net_pnl_bps(fee_bps: float):
    return lambda t, i: 1e4 * _div(t["pnl"][..., i], t["notional"][..., i]) - fee_bps


def metric_list(fees_bps: list[float]) -> list[Metric]:
    ms = [
        Metric("qty_per_h", "Filled qty / live h", "quote sizes", _ratio("qty", "live_s", 3600)),
        Metric("orders_per_h", "Filled orders / live h", "orders", _ratio("orders", "live_s", 3600)),
        Metric("events_per_h", "Fill events / live h", "events", _ratio("events", "live_s", 3600)),
        Metric("spread_captured", "Spread captured", "bps", _ratio("q_spread", "q_spread_n")),
        Metric("book_spread", "Quoted spread at fill", "bps", _ratio("q_book", "q_book_n")),
    ]
    ms += [Metric(f"markout_{h}", f"Markout {h}", "bps", _ratio(f"q_mk_{h}", f"q_mk_{h}_n")) for h in HORIZONS]
    ms += [Metric(f"adverse_{h}", f"Adverse selection {h}", "bps", _adverse(h)) for h in ("1s", "30s")]
    for f in fees_bps:
        tag = f"{f:g}"
        ms.append(Metric(f"pnl_per_h_fee{tag}", f"Net PnL / live h (fee {tag} bps)", "quote/h", _net_pnl_per_h(f)))
        ms.append(Metric(f"pnl_bps_fee{tag}", f"Net PnL / notional (fee {tag} bps)", "bps", _net_pnl_bps(f)))
    return ms


def run_metrics(blocks: Blocks, metrics: list[Metric], counts: np.ndarray) -> dict[str, dict[str, Estimate]]:
    """{run name: {metric key: Estimate}}. All runs use the same resamples."""
    out: dict[str, dict[str, Estimate]] = {}
    for i, name in enumerate(blocks.run_names):
        out[name] = {m.key: estimate(blocks.sums, (lambda t, m=m, i=i: m.stat(t, i)), counts) for m in metrics}
    return out


def paired(blocks: Blocks, metric: Metric, a: int, b: int, kind: str, counts: np.ndarray) -> Estimate:
    """Paired comparison of runs a and b on the same resampled blocks.

    kind = "ratio" (a / b) or "diff" (a - b).
    """

    def stat(t):
        va, vb = metric.stat(t, a), metric.stat(t, b)
        return _div(va, vb) if kind == "ratio" else va - vb

    return estimate(blocks.sums, stat, counts)


def counts_for(blocks: Blocks, reps: int, seed: int) -> np.ndarray:
    return resample_counts(blocks.n_blocks, reps=reps, seed=seed)
