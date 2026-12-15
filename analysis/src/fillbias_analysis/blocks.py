"""Load replay output and reduce it to additive per-block sums.

A results *set* is one replay output directory: `summary.json`, `mid_1s.parquet`
and one `<run>.parquet` of fills per run. Every run in a set saw the same market and
the same live intervals, so all runs share one block grid.

Blocks are fixed wall-clock windows of `block_s` seconds, aligned to the UTC epoch.
Only blocks that contain live time (book synced) are kept. Each kept block carries the
number of live seconds it contains, so rates are "per live hour" and partial blocks
count exactly as much as they should.

Per (run, block), additive columns:
  live_s                  live seconds (same for every run)
  qty                     filled quantity, in units of the quote size
  events                  fill events (partial fills count separately)
  orders                  orders whose first fill falls in the block
  notional                filled notional, quote currency
  q_spread, q_spread_n    sum of qty x spread_captured_bps, and the qty it covers
  q_book, q_book_n        the same for the quoted spread at fill time (book_spread_bps)
  q_mk_<h>, q_mk_<h>_n    the same for each markout horizon (null markouts excluded)
  pnl                     change in gross mark-to-market PnL (cash + position x mid)
                          over the block's *live* time only
  pnl_gap                 re-mark of inventory carried through an outage (position x
                          the mid jump), booked in the block where live data resumes

Why split PnL: while the book is lost the simulated strategy has no quotes but keeps its
position, and the mid it is marked at moves unobserved. That jump is inventory luck over
time we did not observe; mixed into `pnl` it would add noise unrelated to the fill model.
`pnl + pnl_gap` adds up exactly to the total mark-to-market PnL (tested).

Fees are not in `pnl`. They are applied later as fee_bps x notional, because fills do
not depend on the fee.
"""

from __future__ import annotations

import json
from dataclasses import dataclass
from pathlib import Path

import numpy as np
import polars as pl

HORIZONS = ["100ms", "1s", "5s", "30s"]
US = 1_000_000


@dataclass
class RunInfo:
    name: str
    model: str
    latency_us: int
    size: float
    fills: pl.DataFrame


@dataclass
class ResultSet:
    path: Path
    summary: dict
    runs: list[RunInfo]
    mids: pl.DataFrame  # t_us, mid (nullable)

    @property
    def live_intervals(self) -> list[tuple[int, int]]:
        return [tuple(x) for x in self.summary["live_intervals_us"]]

    @property
    def live_hours(self) -> float:
        return float(self.summary["live_hours"])


def load_set(path: Path) -> ResultSet:
    summary = json.loads((path / "summary.json").read_text())
    runs = []
    for r in summary["runs"]:
        cfg = r["config"]
        runs.append(
            RunInfo(
                name=r["name"],
                model=cfg["model"],
                latency_us=int(cfg["latency_us"]),
                size=float(cfg["size"]),
                fills=pl.read_parquet(path / f"{r['name']}.parquet"),
            )
        )
    mids = pl.read_parquet(path / "mid_1s.parquet").sort("t_us")
    return ResultSet(path, summary, runs, mids)


@dataclass
class Blocks:
    """`sums[col]` has shape (n_runs, n_blocks); `start_us` has shape (n_blocks,)."""

    block_s: int
    start_us: np.ndarray
    run_names: list[str]
    sums: dict[str, np.ndarray]

    @property
    def n_blocks(self) -> int:
        return len(self.start_us)


def _live_seconds(starts: np.ndarray, block_us: int, intervals: list[tuple[int, int]]) -> np.ndarray:
    ends = starts + block_us
    live = np.zeros(len(starts))
    for a, b in intervals:
        live += np.clip(np.minimum(ends, b) - np.maximum(starts, a), 0, None)
    return live / US


class _Mids:
    """The 1 s mid grid, with as-of lookups that skip the nulls while the book was lost."""

    def __init__(self, mids: pl.DataFrame):
        m = mids.drop_nulls("mid")
        self.t = m["t_us"].to_numpy()
        self.v = m["mid"].to_numpy().astype(float)

    def before(self, t: np.ndarray) -> np.ndarray:
        """Last mid at or before t."""
        i = np.clip(np.searchsorted(self.t, t, side="right") - 1, 0, len(self.t) - 1)
        return self.v[i]

    def after(self, t: np.ndarray) -> np.ndarray:
        """First mid at or after t."""
        i = np.clip(np.searchsorted(self.t, t, side="left"), 0, len(self.t) - 1)
        return self.v[i]


def _state(fills: pl.DataFrame, t: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    """Cash and position after all fills strictly before each time in t."""
    side = np.where(fills["side"].to_numpy() == "buy", 1.0, -1.0)
    cash = np.concatenate([[0.0], -np.cumsum(side * fills["notional"].to_numpy())])
    pos = np.concatenate([[0.0], fills["position_after"].to_numpy().astype(float)])
    j = np.searchsorted(fills["t_us"].to_numpy(), t, side="left")
    return cash[j], pos[j]


def make_blocks(rs: ResultSet, block_s: int = 300) -> Blocks:
    block_us = block_s * US
    iv = rs.live_intervals
    if not iv:
        raise ValueError(f"{rs.path}: no live intervals")
    first = iv[0][0] // block_us * block_us
    last = iv[-1][1]
    all_starts = np.arange(first, last, block_us, dtype=np.int64)
    live_all = _live_seconds(all_starts, block_us, iv)
    keep = live_all > 0
    starts = all_starts[keep]
    n = len(starts)
    # Map an absolute block number to its kept index.
    kept_idx = np.full(len(all_starts), -1)
    kept_idx[keep] = np.arange(n)
    # Live segments: each live interval cut at block boundaries. Segment k runs [s, e) and
    # belongs to block seg_blk[k]; seg_first marks segments that open a live interval.
    mids = _Mids(rs.mids)
    seg_s, seg_e, seg_blk, seg_first = [], [], [], []
    for a, b_ in iv:
        cuts = np.arange((a // block_us + 1) * block_us, b_, block_us, dtype=np.int64)
        edges = np.concatenate([[a], cuts, [b_]])
        seg_s += list(edges[:-1])
        seg_e += list(edges[1:])
        seg_blk += list(kept_idx[(edges[:-1] - first) // block_us])
        seg_first += [True] + [False] * len(cuts)
    seg_s, seg_e = np.array(seg_s), np.array(seg_e)
    seg_blk, seg_first = np.array(seg_blk), np.array(seg_first)
    # Open a live interval at the first mid after the resync; otherwise as-of, so segments
    # inside one live interval telescope exactly.
    mid_s = np.where(seg_first, mids.after(seg_s), mids.before(seg_s))
    mid_e = mids.before(seg_e)
    # Re-mark at each resync, against the last mid before the loss.
    gap_k = np.flatnonzero(seg_first)[1:]

    cols: dict[str, list[np.ndarray]] = {}

    def put(name: str, arr: np.ndarray) -> None:
        cols.setdefault(name, []).append(arr)

    for run in rs.runs:
        f = run.fills.sort("t_us", "order_id")
        b_abs = ((f["t_us"].to_numpy() - first) // block_us).astype(np.int64)
        b = kept_idx[b_abs]
        if (b < 0).any():
            raise ValueError(f"{run.name}: fill outside live blocks")
        q = f["qty"].to_numpy() / run.size
        first_fill = f["order_id"].is_first_distinct().to_numpy()
        put("live_s", live_all[keep])
        put("qty", np.bincount(b, weights=q, minlength=n))
        put("events", np.bincount(b, minlength=n).astype(float))
        put("orders", np.bincount(b, weights=first_fill.astype(float), minlength=n))
        put("notional", np.bincount(b, weights=f["notional"].to_numpy(), minlength=n))
        weighted = [("spread_captured_bps", "q_spread"), ("book_spread_bps", "q_book")]
        weighted += [(f"markout_{h}_bps", f"q_mk_{h}") for h in HORIZONS]
        for col, out in weighted:
            v = f[col].to_numpy()
            ok = np.isfinite(v)
            put(out, np.bincount(b[ok], weights=(q * v)[ok], minlength=n))
            put(f"{out}_n", np.bincount(b[ok], weights=q[ok], minlength=n))
        cash_s, pos_s = _state(f, seg_s)
        cash_e, pos_e = _state(f, seg_e)
        seg_pnl = (cash_e + pos_e * mid_e) - (cash_s + pos_s * mid_s)
        put("pnl", np.bincount(seg_blk, weights=seg_pnl, minlength=n))
        jump = pos_s[gap_k] * (mid_s[gap_k] - mid_e[gap_k - 1])
        put("pnl_gap", np.bincount(seg_blk[gap_k], weights=jump, minlength=n))

    sums = {k: np.stack(v) for k, v in cols.items()}
    return Blocks(block_s, starts, [r.name for r in rs.runs], sums)


def total_pnl(run: RunInfo, mids: pl.DataFrame, end_us: int) -> float:
    """Gross MTM PnL at `end_us`, computed directly (for the telescoping check)."""
    cash, pos = _state(run.fills.sort("t_us", "order_id"), np.array([end_us]))
    return float(cash[0] + pos[0] * _Mids(mids).before(np.array([end_us]))[0])
