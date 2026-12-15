"""End to end: a synthetic results directory with an exact answer, through the report CLI."""

import json

import numpy as np
import polars as pl
import pytest

from fillbias_analysis.report import main

US = 1_000_000
T0 = 1_797_328_800 * US
MODELS = ["touch", "queue-ahead", "queue-prop", "queue-behind", "through"]
# Fills per base fill: touch fills exactly twice what queue-prop fills, in every block.
MULT = {"touch": 2, "queue-ahead": 1, "queue-prop": 1, "queue-behind": 1, "through": 1}


def write_results(root, hours=2, set_name="headline", latency_us=0):
    d = root / set_name
    d.mkdir(parents=True)
    rng = np.random.default_rng(0)
    end = T0 + hours * 3600 * US
    base_t = np.sort(rng.integers(T0, end, 400))
    runs = []
    for m in MODELS:
        rows, pos = [], 0.0
        for k, t in enumerate(base_t):
            for j in range(MULT[m]):
                side = "buy" if (k + j) % 2 == 0 else "sell"
                pos = round(pos + (0.001 if side == "buy" else -0.001), 6)
                rows.append(dict(t_us=int(t) + j, order_id=len(rows) + 1, side=side, px=100.0, qty=0.001,
                                 notional=0.1, position_after=pos, spread_captured_bps=0.5, book_spread_bps=1.0,
                                 markout_100ms_bps=-0.5, markout_1s_bps=-1.0, markout_5s_bps=-1.0,
                                 markout_30s_bps=None if k % 10 == 0 else -1.5))
        name = f"{m}_lat{latency_us // 1000}ms_fee0bps"
        pl.DataFrame(rows).write_parquet(d / f"{name}.parquet")
        runs.append({"name": name,
                     "config": {"model": m, "latency_us": latency_us, "size": "0.00100000",
                                "inventory_limit": "0.01000000", "requote_on_fill": True},
                     # Made-up whole-run split; only its consistency is checked.
                     "pnl_spread_captured": 0.05 * MULT[m], "pnl_mid_move": -0.02 * MULT[m],
                     "pnl_mtm_last_mid": 0.03 * MULT[m], "fees": 0.0})
    grid = np.arange(T0 + US, end + 1, US)
    pl.DataFrame({"t_us": grid, "mid": np.full(len(grid), 100.0)}).write_parquet(d / "mid_1s.parquet")
    (d / "summary.json").write_text(json.dumps(
        {"live_intervals_us": [[T0, end]], "live_hours": hours, "runs": runs}))


def test_report_end_to_end(tmp_path):
    write_results(tmp_path / "res")
    out = tmp_path / "report"
    main([str(tmp_path / "res"), "--out", str(out), "--reps", "200", "--sensitivity", "5,15", "--fees-bps", "0,1"])
    for f in ["results.md", "results.json", "fill_ratio.png", "markout_curve.png", "pnl_inventory.png",
              "block_sensitivity.png"]:
        assert (out / f).stat().st_size > 0, f
    js = json.loads((out / "results.json").read_text())
    h = js["sets"]["headline"]
    assert h["n_blocks"] == 24
    assert h["vs_ref"]["touch"]["markout_5s_diff"]["point"] == pytest.approx(0.0)
    r = h["vs_ref"]["touch"]["qty_ratio"]
    # Exactly 2x in every block, so every bootstrap replicate is exactly 2.
    assert r["point"] == pytest.approx(2.0) and r["lo"] == pytest.approx(2.0) and r["hi"] == pytest.approx(2.0)
    pm = h["per_model"]["queue-prop"]
    assert pm["qty_per_h"]["point"] == pytest.approx(200.0)  # 400 fills of one quote size in 2 h
    assert pm["markout_30s"]["point"] == pytest.approx(-1.5)  # null markouts excluded, not zero
    assert pm["spread_captured"]["point"] == pytest.approx(0.5)
    d = h["pnl_decomposition_usdt"]["touch"]
    assert d["gross"] == pytest.approx(d["check_mtm_plus_fees"]) and d["gross"] == pytest.approx(0.06)
    assert "**Gross PnL decomposition**" in (out / "results.md").read_text()
    assert pm["book_spread"]["point"] == pytest.approx(1.0)
    # Constant mid, 0.1 USDT notional per fill, alternating sides at the same price: PnL 0.
    assert pm["pnl_per_h_fee0"]["point"] == pytest.approx(0.0, abs=1e-9)
    # A 1 bps maker fee on 20 USDT notional per hour costs 0.002 USDT/h, and 1 bps of notional.
    assert pm["pnl_per_h_fee1"]["point"] == pytest.approx(-0.002)
    assert pm["pnl_bps_fee1"]["point"] == pytest.approx(-1.0)


def test_latency_sweep_table_and_mixed_set_rejected(tmp_path):
    write_results(tmp_path / "res")
    write_results(tmp_path / "res", set_name="latency_50ms", latency_us=50_000)
    out = tmp_path / "report"
    main([str(tmp_path / "res"), "--out", str(out), "--reps", "100", "--sensitivity", "5"])
    md = (out / "results.md").read_text()
    assert "**Order-latency sweep**" in md
    assert "| 0 ms (headline) | 2.00 [2.00, 2.00]" in md
    assert "| 50 ms (latency_50ms) | 2.00 [2.00, 2.00]" in md
    assert "latency 50 ms" in md  # robustness row says which latency
    # Same synthetic fills at both latencies: the paired cross-set ratio is exactly 1.
    vh = json.loads((out / "results.json").read_text())["sets"]["latency_50ms"]["reference_vs_headline"]
    assert vh["qty_ratio"]["lo"] == pytest.approx(1.0) and vh["qty_ratio"]["hi"] == pytest.approx(1.0)
    assert vh["markout_1s_diff"]["point"] == pytest.approx(0.0, abs=1e-12)

    # Two latencies in one set: the report must refuse, not keep one of them silently.
    mixed = tmp_path / "mixed"
    write_results(mixed)
    write_results(mixed, set_name="tmp", latency_us=50_000)
    s = json.loads((mixed / "headline" / "summary.json").read_text())
    for f in (mixed / "tmp").glob("*_lat50ms_*.parquet"):
        f.rename(mixed / "headline" / f.name)
    s["runs"] += json.loads((mixed / "tmp" / "summary.json").read_text())["runs"]
    (mixed / "headline" / "summary.json").write_text(json.dumps(s))
    for f in (mixed / "tmp").iterdir():
        f.unlink()
    (mixed / "tmp").rmdir()
    with pytest.raises(SystemExit, match="one run per model"):
        main([str(mixed), "--out", str(tmp_path / "r2"), "--reps", "50", "--sensitivity", "5"])
