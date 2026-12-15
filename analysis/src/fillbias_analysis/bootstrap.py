"""Block bootstrap over time blocks, for ratio statistics of block sums.

Why blocks and not fills: fills cluster in time (bursts of trading, trending
minutes), so neighbouring fills share their markouts. Resampling individual fills
would treat them as independent and give intervals that are too narrow. We resample
whole wall-clock blocks (default 5 minutes) instead: dependence *within* a block is
preserved, and only dependence *across* block boundaries is lost. That's an acceptable
approximation when the block is long compared with the markout horizons (30 s at most).

Mechanics. Each block contributes a vector of additive sums (filled quantity,
quantity x markout, live seconds, ...). A statistic is a function of the column totals,
e.g. a quantity-weighted mean markout = sum(q*m) / sum(q). A bootstrap replicate draws
n blocks with replacement. Its totals are `counts @ block_sums`, where `counts[i]` is how
often block i was drawn. Using the same `counts` for every run makes comparisons between
runs *paired*: they are evaluated on the same resampled market.

This is the non-overlapping ("Carlstein") block bootstrap with a percentile interval.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Callable

import numpy as np

DEFAULT_REPS = 2000
DEFAULT_SEED = 20261215


def resample_counts(n_blocks: int, reps: int = DEFAULT_REPS, seed: int = DEFAULT_SEED) -> np.ndarray:
    """(reps, n_blocks) matrix of how many times each block is drawn in each replicate."""
    if n_blocks < 2:
        raise ValueError("need at least 2 blocks to bootstrap")
    rng = np.random.default_rng(seed)
    draws = rng.integers(0, n_blocks, size=(reps, n_blocks))
    counts = np.zeros((reps, n_blocks), dtype=np.int64)
    np.add.at(counts, (np.repeat(np.arange(reps), n_blocks), draws.ravel()), 1)
    return counts


@dataclass(frozen=True)
class Estimate:
    point: float
    lo: float
    hi: float
    n_blocks: int

    def fmt(self, digits: int = 2) -> str:
        return f"{self.point:.{digits}f} [{self.lo:.{digits}f}, {self.hi:.{digits}f}]"


def estimate(
    block_sums: dict[str, np.ndarray],
    stat: Callable[[dict[str, np.ndarray]], np.ndarray],
    counts: np.ndarray,
    level: float = 0.95,
) -> Estimate:
    """Point estimate and percentile CI of `stat`.

    `block_sums` maps a column name to a (..., n_blocks) array; `stat` maps totals
    (the same names, with the block axis summed away) to an array. With `counts` of
    shape (reps, n_blocks), each total becomes (reps, ...) for the bootstrap
    distribution. Replicates where the statistic is undefined (NaN, e.g. no fills)
    are dropped.
    """
    totals = {k: v.sum(axis=-1) for k, v in block_sums.items()}
    point = float(stat(totals))
    boot_totals = {k: np.tensordot(counts, v, axes=([1], [-1])) for k, v in block_sums.items()}
    dist = np.asarray(stat(boot_totals), dtype=float)
    dist = dist[np.isfinite(dist)]
    a = (1 - level) / 2
    lo, hi = (np.quantile(dist, [a, 1 - a]) if dist.size else (np.nan, np.nan))
    return Estimate(point, float(lo), float(hi), counts.shape[1])


def ratio(num: str, den: str, scale: float = 1.0) -> Callable[[dict[str, np.ndarray]], np.ndarray]:
    """Statistic `scale * total[num] / total[den]` (NaN where the denominator is 0)."""

    def f(t: dict[str, np.ndarray]) -> np.ndarray:
        with np.errstate(invalid="ignore", divide="ignore"):
            return scale * np.asarray(t[num], dtype=float) / np.asarray(t[den], dtype=float)

    return f
