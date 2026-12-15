"""Block reduction on a hand-built results set with known answers."""

import json

import numpy as np
import polars as pl
import pytest

from fillbias_analysis.blocks import load_set, make_blocks, total_pnl

US = 1_000_000
T0 = 1_797_328_800 * US  # 10:00:00 UTC, aligned to any block length used here


def write_set(path, fills, live, mids):
    path.mkdir()
    cols = ["markout_100ms_bps", "markout_1s_bps", "markout_5s_bps", "markout_30s_bps"]
    rows = []
    for t, side, px, qty, pos, mk in fills:
        rows.append(
            dict(t_us=t, order_id=len(rows) + 1, side=side, px=px, qty=qty, notional=px * qty,
                 position_after=pos, spread_captured_bps=1.0, book_spread_bps=2.0, **{c: mk for c in cols})
        )
    pl.DataFrame(rows).write_parquet(path / "r.parquet")
    pl.DataFrame({"t_us": [m[0] for m in mids], "mid": [m[1] for m in mids]}).write_parquet(path / "mid_1s.parquet")
    summary = {
        "live_intervals_us": live,
        "live_hours": sum(b - a for a, b in live) / 3.6e9,
        "runs": [{"name": "r", "config": {"model": "touch", "latency_us": 0, "size": "0.5"}}],
    }
    (path / "summary.json").write_text(json.dumps(summary))


def test_sums_rates_and_telescoping_pnl(tmp_path):
    # Live 10:00:00–10:12:00, then a 6-minute outage, then 10:18:00–10:20:00.
    live = [[T0, T0 + 720 * US], [T0 + 1080 * US, T0 + 1200 * US]]
    fills = [
        (T0 + 10 * US, "buy", 100.0, 1.0, 1.0, 2.0),
        (T0 + 400 * US, "sell", 102.0, 0.5, 0.5, None),
        (T0 + 1100 * US, "sell", 101.0, 0.5, 0.0, -4.0),
    ]
    mids = [(T0 + k * 60 * US, 100.0 + k * 0.1) for k in range(21)]
    write_set(tmp_path / "s", fills, live, mids)
    rs = load_set(tmp_path / "s")
    b = make_blocks(rs, block_s=300)
    # Blocks 10:00, 10:05, 10:10 (2 min live), 10:15 (2 min live from 10:18); 10:20 has none.
    assert b.n_blocks == 4
    assert b.sums["live_s"][0].tolist() == [300, 300, 120, 120]
    assert b.sums["live_s"][0].sum() == pytest.approx(rs.live_hours * 3600)
    assert b.sums["qty"][0].tolist() == [2.0, 1.0, 0.0, 1.0]  # in units of size 0.5
    assert b.sums["orders"][0].sum() == 3
    # The null markout is excluded from both numerator and its quantity.
    assert b.sums["q_mk_1s_n"][0].tolist() == [2.0, 0.0, 0.0, 1.0]
    assert b.sums["q_mk_1s"][0].tolist() == [4.0, 0.0, 0.0, -4.0]
    # 0.5 BTC is carried through the 10:12–10:18 outage while the mid moves 101.2 -> 101.8:
    # that re-mark is kept out of `pnl` and booked as `pnl_gap` in the 10:15 block.
    assert b.sums["pnl_gap"][0].tolist() == pytest.approx([0, 0, 0, 0.5 * 0.6])
    # Live PnL plus outage re-marks add up to the directly computed end PnL.
    end = live[-1][1]
    total = b.sums["pnl"][0].sum() + b.sums["pnl_gap"][0].sum()
    assert total == pytest.approx(total_pnl(rs.runs[0], rs.mids, end))
    # Flat at the end: PnL = cash = -100 + 51 + 50.5.
    assert total_pnl(rs.runs[0], rs.mids, end) == pytest.approx(1.5)


def test_block_length_changes_grid_not_totals(tmp_path):
    live = [[T0, T0 + 3600 * US]]
    rng = np.random.default_rng(0)
    pos = 0.0
    fills = []
    for k, t in enumerate(sorted(rng.integers(T0, T0 + 3600 * US, 200))):
        side = "buy" if k % 2 == 0 else "sell"
        pos += 0.5 if side == "buy" else -0.5
        fills.append((int(t), side, 100.0 + rng.normal(), 0.5, pos, float(rng.normal())))
    mids = [(T0 + k * US, 100.0 + 0.01 * np.sin(k / 50)) for k in range(0, 3600, 1)]
    write_set(tmp_path / "s", fills, live, mids)
    rs = load_set(tmp_path / "s")
    totals = {}
    for L in (60, 300, 900):
        b = make_blocks(rs, block_s=L)
        assert b.n_blocks == 3600 // L
        totals[L] = {k: v.sum() for k, v in b.sums.items()}
    for k in totals[60]:
        assert totals[300][k] == pytest.approx(totals[60][k])
        assert totals[900][k] == pytest.approx(totals[60][k])
