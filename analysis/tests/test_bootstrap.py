"""The bootstrap on synthetic data with a known answer.

1. Calibration: on data whose true mean is known, the 95% block-bootstrap interval
   covers it in roughly 95% of independent repetitions.
2. Why blocks: with strongly autocorrelated "fills", a bootstrap that resamples
   individual fills under-covers badly, while the block bootstrap stays close to 95%.
3. Ratio statistics: a quantity-weighted mean is estimated correctly and paired
   comparisons see the same resample.
"""

import numpy as np

from fillbias_analysis.bootstrap import estimate, ratio, resample_counts

TRUE_MEAN = 0.5


def ar1_fills(rng: np.random.Generator, n_blocks: int, per_block: int, phi: float) -> np.ndarray:
    """AR(1) markout series, mean TRUE_MEAN, unit marginal variance, laid out in blocks."""
    n = n_blocks * per_block
    e = rng.standard_normal(n) * np.sqrt(1 - phi**2)
    x = np.empty(n)
    x[0] = rng.standard_normal()
    for i in range(1, n):
        x[i] = phi * x[i - 1] + e[i]
    return (TRUE_MEAN + x).reshape(n_blocks, per_block)


def coverage(phi: float, per_block: int, n_total: int = 1200, reps_outer: int = 200) -> float:
    """Share of repetitions whose 95% CI covers TRUE_MEAN.

    `per_block=1` makes every fill its own block: the naive i.i.d. bootstrap.
    """
    rng = np.random.default_rng(7)
    n_blocks = n_total // per_block
    hits = 0
    for k in range(reps_outer):
        x = ar1_fills(rng, n_blocks, per_block, phi)
        sums = {"m": x.sum(axis=1), "q": np.full(n_blocks, per_block, float)}
        counts = resample_counts(n_blocks, reps=400, seed=1000 + k)
        est = estimate(sums, ratio("m", "q"), counts)
        hits += est.lo <= TRUE_MEAN <= est.hi
    return hits / reps_outer


def test_block_bootstrap_is_calibrated_on_independent_data():
    c = coverage(phi=0.0, per_block=20)
    assert 0.90 <= c <= 0.99, c


def test_blocks_must_be_long_compared_with_the_dependence():
    # phi = 0.9: correlation length ~10 fills; the variance of the mean is ~19x the
    # i.i.d. value. Resampling single fills ignores that and covers far less than 95%.
    # Coverage rises as blocks grow past the correlation length (measured 2026-12-15:
    # 0.30 / 0.62 / 0.84 / 0.90 for blocks of 1 / 5 / 20 / 50 fills).
    c1, c5, c20, c50 = (coverage(0.9, pb) for pb in (1, 5, 20, 50))
    assert c1 < 0.5, c1
    assert c1 < c5 < c20 <= c50, (c1, c5, c20, c50)
    assert c50 >= 0.88, c50


def test_weighted_ratio_point_and_paired_comparison():
    q = np.array([1.0, 3.0, 0.0, 2.0])
    qm = np.array([2.0, 3.0, 0.0, -2.0])  # block-level sums of q*m
    counts = resample_counts(4, reps=500, seed=3)
    est = estimate({"qm": qm, "q": q}, ratio("qm", "q"), counts)
    assert est.point == (2 + 3 - 2) / 6
    assert est.lo <= est.point <= est.hi
    # Paired difference of a run with itself is exactly zero in every replicate.
    both = {"a": np.stack([qm, qm]), "q": np.stack([q, q])}

    def diff(t):
        with np.errstate(invalid="ignore", divide="ignore"):
            r = t["a"] / t["q"]
        return r[..., 0] - r[..., 1]

    d = estimate(both, diff, counts)
    assert d.point == 0 and d.lo == 0 and d.hi == 0


def test_resample_counts_rows_sum_to_n():
    c = resample_counts(37, reps=50, seed=0)
    assert c.shape == (50, 37)
    assert (c.sum(axis=1) == 37).all()
