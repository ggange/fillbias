"""Results tables (Markdown + JSON) and charts from a directory of replay result sets.

    uv run fillbias-report <results dir> --out <report dir>

`<results dir>` holds one subdirectory per set, as written by scripts/run_replays.sh
(headline, requote_off, size_0.01). Every interval is a 95% percentile interval from a
non-overlapping block bootstrap over wall-clock blocks of live time. Within a set, all runs
are resampled with the same blocks, so comparisons between models are paired.

Parameters that are open decisions are flags, not constants:
  --reference   the cancel allocation the other models are compared against
  --block-min   the bootstrap block length; --sensitivity re-runs the key paired
                statistics at other lengths
  --fees-bps    maker fee levels applied to filled notional (fills do not depend on fees)
"""

from __future__ import annotations

import argparse
import json
import re
from pathlib import Path

import numpy as np

from . import plots
from .blocks import HORIZONS, Blocks, ResultSet, load_set, make_blocks
from .bootstrap import DEFAULT_SEED, Estimate
from .metrics import counts_for, metric_list, paired, run_metrics

HORIZON_S = {"100ms": 0.1, "1s": 1.0, "5s": 5.0, "30s": 30.0}


def _model_index(rs: ResultSet) -> dict[str, int]:
    idx = {r.model: i for i, r in enumerate(rs.runs)}
    if len(idx) != len(rs.runs):
        # Several latencies or fees in one set would silently overwrite each other here.
        raise SystemExit(f"{rs.path}: one run per model expected, got {[r.name for r in rs.runs]}; "
                         "run one latency per set (scripts/run_replays.sh does)")
    return idx


def _est_json(e: Estimate) -> dict:
    return {"point": e.point, "lo": e.lo, "hi": e.hi, "n_blocks": e.n_blocks}


def analyse_set(rs: ResultSet, block_s: int, reference: str, fees: list[float], reps: int, seed: int) -> dict:
    b = make_blocks(rs, block_s)
    c = counts_for(b, reps, seed)
    ms = metric_list(fees)
    mk = {m.key: m for m in ms}
    per_run = run_metrics(b, ms, c)
    idx = _model_index(rs)
    if reference not in idx:
        raise SystemExit(f"{rs.path}: reference model {reference!r} not in {sorted(idx)}")
    ref = idx[reference]
    vs_ref = {}
    for model, i in idx.items():
        if i == ref:
            continue
        vs_ref[model] = {
            "qty_ratio": paired(b, mk["qty_per_h"], i, ref, "ratio", c),
            "orders_ratio": paired(b, mk["orders_per_h"], i, ref, "ratio", c),
            "markout_1s_diff": paired(b, mk["markout_1s"], i, ref, "diff", c),
            "markout_5s_diff": paired(b, mk["markout_5s"], i, ref, "diff", c),
            "markout_30s_diff": paired(b, mk["markout_30s"], i, ref, "diff", c),
            **{f"pnl_per_h_fee{f:g}_diff": paired(b, mk[f"pnl_per_h_fee{f:g}"], i, ref, "diff", c) for f in fees},
        }
    return {
        "blocks": b,
        "n_blocks": b.n_blocks,
        "live_hours": rs.live_hours,
        "per_model": {rs.runs[i].model: per_run[rs.runs[i].name] for i in range(len(rs.runs))},
        "vs_ref": vs_ref,
        "config": rs.summary["runs"][0]["config"],
    }


def sensitivity(rs: ResultSet, lengths_s: list[int], reference: str, reps: int, seed: int) -> dict[str, dict[int, Estimate]]:
    idx = _model_index(rs)
    mk = {m.key: m for m in metric_list([0.0])}
    out: dict[str, dict[int, Estimate]] = {
        "touch / ref filled qty": {},
        "through / ref filled qty": {},
        "touch − ref markout 1 s, bps": {},
        f"{reference} markout 30 s, bps": {},
    }
    for L in lengths_s:
        b = make_blocks(rs, L)
        if b.n_blocks < 2:
            continue
        c = counts_for(b, reps, seed)
        t, r, th = idx["touch"], idx[reference], idx["through"]
        out["touch / ref filled qty"][L] = paired(b, mk["qty_per_h"], t, r, "ratio", c)
        out["through / ref filled qty"][L] = paired(b, mk["qty_per_h"], th, r, "ratio", c)
        out["touch − ref markout 1 s, bps"][L] = paired(b, mk["markout_1s"], t, r, "diff", c)
        out[f"{reference} markout 30 s, bps"][L] = run_metrics(b, [mk["markout_30s"]], c)[rs.runs[r].name]["markout_30s"]
    return out


def _series(rs: ResultSet) -> tuple[np.ndarray, dict, dict]:
    """Cumulative live-time PnL and position on the 1 s mid grid (NaN while the book is lost).

    Increments that span an outage are dropped, matching `pnl` in `blocks` (the re-mark of
    carried inventory is reported separately, not plotted).
    """
    t = rs.mids["t_us"].to_numpy()
    mid = rs.mids["mid"].to_numpy().astype(float)
    pnl, pos = {}, {}
    for r in rs.runs:
        f = r.fills.sort("t_us", "order_id")
        side = np.where(f["side"].to_numpy() == "buy", 1.0, -1.0)
        cash = np.concatenate([[0.0], -np.cumsum(side * f["notional"].to_numpy())])
        p = np.concatenate([[0.0], f["position_after"].to_numpy().astype(float)])
        j = np.searchsorted(f["t_us"].to_numpy(), t, side="left")
        mtm = cash[j] + p[j] * mid
        inc = np.nan_to_num(np.diff(mtm, prepend=mtm[0]), nan=0.0)
        live = np.isfinite(mid)
        pnl[r.model] = np.where(live, np.cumsum(inc), np.nan)
        pos[r.model] = np.where(live, p[j], np.nan)
    return (t - t[0]) / 3.6e9, pnl, pos


def time_at_limit(rs: ResultSet) -> dict[str, float]:
    """Share of live 1 s grid points with |position| at the inventory limit (descriptive, no CI)."""
    lim = rs.summary["runs"][0]["config"].get("inventory_limit")
    if not lim:
        return {}
    _, _, pos = _series(rs)
    return {m: float(np.nanmean(np.abs(p) >= float(lim) - 1e-12)) for m, p in pos.items()}


def _md_table(header: list[str], rows: list[list[str]]) -> str:
    out = ["| " + " | ".join(header) + " |", "|" + "|".join(["---"] + ["--:"] * (len(header) - 1)) + "|"]
    out += ["| " + " | ".join(r) + " |" for r in rows]
    return "\n".join(out)


def vs_headline(results: dict, set_name: str, model: str, reps: int, seed: int) -> dict[str, Estimate] | None:
    """`model` in `set_name` against `model` in the headline set, paired on the same blocks.

    Valid only when both sets were replayed from the same capture, so their blocks cover
    the same time; otherwise returns None.
    """
    a, h = results[set_name]["blocks"], results["headline"]["blocks"]
    if a.block_s != h.block_s or not np.array_equal(a.start_us, h.start_us):
        return None
    ia, ih = list(results[set_name]["per_model"]).index(model), list(results["headline"]["per_model"]).index(model)
    both = Blocks(a.block_s, a.start_us, [a.run_names[ia], h.run_names[ih]],
                  {k: np.stack([a.sums[k][ia], h.sums[k][ih]]) for k in a.sums})
    c = counts_for(both, reps, seed)
    mk = {m.key: m for m in metric_list([0.0])}
    return {"qty_ratio": paired(both, mk["qty_per_h"], 0, 1, "ratio", c),
            "markout_1s_diff": paired(both, mk["markout_1s"], 0, 1, "diff", c)}


def set_order(name: str) -> tuple[int, int, str]:
    """headline first, then the robustness sets by name, then latency sets by latency."""
    if name == "headline":
        return (0, 0, name)
    m = re.fullmatch(r"latency_(\d+)ms", name)
    return (2, int(m.group(1)), name) if m else (1, 0, name)


def decomposition(rs: ResultSet) -> dict[str, dict[str, float]]:
    """R5.7, from replay's exact integer split: gross PnL over the whole run, marked to the
    last mid, = spread captured at the fills + what the mid did afterwards. Whole run means
    outages included (unlike the per-hour figures, which use live time only)."""
    out = {}
    for r in rs.summary["runs"]:
        sc, mm = r.get("pnl_spread_captured"), r.get("pnl_mid_move")
        if sc is None or mm is None:
            continue
        out[r["config"]["model"]] = {"spread_captured": sc, "mid_move": mm, "gross": sc + mm,
                                     "check_mtm_plus_fees": r["pnl_mtm_last_mid"] + r["fees"]}
    return out


def _same_but_latency(a: dict, b: dict) -> bool:
    keys = ("size", "inventory_limit", "requote_on_fill")
    return all(a.get(k) == b.get(k) for k in keys)


def _latency_table(results: dict, reference: str) -> list[str]:
    """Headline settings at each simulated order latency, if the sweep was run."""
    h = results["headline"]["config"]
    sweep = sorted(((s["config"]["latency_us"], k) for k, s in results.items()
                    if _same_but_latency(s["config"], h)), key=lambda x: x[0])
    if len({lat for lat, _ in sweep}) < 2:
        return []
    rows = []
    for lat, k in sweep:
        s = results[k]
        ref = s["per_model"][reference]
        vh = s.get("ref_vs_headline")
        rows.append([f"{lat / 1000:g} ms ({k})", s["vs_ref"]["touch"]["qty_ratio"].fmt(2),
                     s["vs_ref"]["through"]["qty_ratio"].fmt(2), s["vs_ref"]["touch"]["markout_1s_diff"].fmt(2),
                     ref["qty_per_h"].fmt(0),
                     "1" if k == "headline" else vh["qty_ratio"].fmt(2) if vh else "n/a (other data)",
                     "0" if k == "headline" else vh["markout_1s_diff"].fmt(2) if vh else "n/a (other data)"])
    head = ["order latency", "touch / ref filled qty", "through / ref filled qty", "touch − ref markout 1 s (bps)",
            f"{reference} filled qty / live h", f"{reference} filled qty vs 0 ms (paired)",
            f"{reference} Δ markout 1 s vs 0 ms (bps, paired)"]
    return ["**Order-latency sweep** (headline settings; latency added to placements and cancels, "
            "on top of the real feed delay, which is not simulated)", "", _md_table(head, rows), ""]


def render_markdown(results: dict, sens: dict, reference: str, fees: list[float], block_s: int) -> str:
    h = results["headline"]
    cfg = h["config"]
    lines = [
        f"Headline set: size {float(cfg['size']):g} BTC, requote on fill {cfg['requote_on_fill']}, "
        f"inventory limit {float(cfg['inventory_limit']):g} BTC, latency {cfg['latency_us'] / 1000:g} ms. "
        f"{h['live_hours']:.2f} live hours in {h['n_blocks']} blocks of {block_s // 60} min. "
        "Brackets: 95% block-bootstrap interval.",
        "",
        "**Per model**",
        "",
    ]
    rows = []
    for m in plots.MODEL_ORDER:
        r = h["per_model"].get(m)
        if r is None:
            continue
        row = [m, r["qty_per_h"].fmt(0), r["markout_1s"].fmt(2), r["markout_30s"].fmt(2)]
        row += [r[f"pnl_bps_fee{f:g}"].fmt(2) for f in fees]
        row += [r[f"pnl_per_h_fee{f:g}"].fmt(1) for f in fees]
        row += [f"{100 * h['at_limit'][m]:.1f}%" if m in h["at_limit"] else "n/a"]
        rows.append(row)
    header = ["model", "filled qty / live h (quote sizes)", "markout 1 s (bps)", "markout 30 s (bps)"]
    header += [f"net PnL / notional, fee {f:g} bps (bps)" for f in fees]
    header += [f"net PnL / live h, fee {f:g} bps (USDT)" for f in fees]
    header += ["time at inventory limit"]
    lines += [_md_table(header, rows), "", f"**Paired against `{reference}`** (same resampled blocks)", ""]
    rows = []
    for m in plots.MODEL_ORDER:
        v = h["vs_ref"].get(m)
        if v is None:
            continue
        rows.append([m, v["qty_ratio"].fmt(2), v["markout_1s_diff"].fmt(2), v["markout_5s_diff"].fmt(2),
                     v["markout_30s_diff"].fmt(2)]
                    + [v[f"pnl_per_h_fee{f:g}_diff"].fmt(1) for f in fees])
    lines += [_md_table(["model", "filled qty ratio", "Δ markout 1 s (bps)", "Δ markout 5 s (bps)",
                         "Δ markout 30 s (bps)"]
                        + [f"Δ PnL / live h, fee {f:g} bps (USDT)" for f in fees], rows), ""]
    dec = h.get("decomposition") or {}
    if dec:
        lines += ["**Gross PnL decomposition** (headline set, whole run including outages, USDT; "
                  "spread captured + mid move afterwards = gross PnL marked to the last mid)", ""]
        rows = [[m, f"{d['spread_captured']:.2f}", f"{d['mid_move']:.2f}", f"{d['gross']:.2f}"]
                for m in plots.MODEL_ORDER if (d := dec.get(m))]
        lines += [_md_table(["model", "spread captured", "mid move after fill", "gross PnL"], rows), ""]
    lines += ["**Robustness: filled-quantity ratio against "
              f"`{reference}` in each set**", ""]
    rows = []
    for set_name, s in results.items():
        cfg = s["config"]
        lim = cfg.get("inventory_limit")
        desc = (f"size {float(cfg['size']):g}, requote {'on' if cfg['requote_on_fill'] else 'off'}, "
                f"limit {f'{float(lim):g}' if lim else 'none'}")
        if cfg["latency_us"]:
            desc += f", latency {cfg['latency_us'] / 1000:g} ms"
        rows.append([set_name, desc] + [s["vs_ref"][m]["qty_ratio"].fmt(2) if m in s["vs_ref"] else "1"
                                        for m in plots.MODEL_ORDER])
    lines += [_md_table(["set", "settings"] + plots.MODEL_ORDER, rows), ""]
    lines += _latency_table(results, reference)
    lines += ["**Block-length sensitivity** (headline set)", ""]
    lens = sorted({L for v in sens.values() for L in v})
    rows = [[k] + [v[L].fmt(2) if L in v else "" for L in lens] for k, v in sens.items()]
    nb = {L: e.n_blocks for v in sens.values() for L, e in v.items()}
    lines += [_md_table(["statistic"] + [f"{L // 60} min (n={nb[L]})" for L in lens], rows), ""]
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("results", type=Path)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--reference", default="queue-prop")
    ap.add_argument("--block-min", type=float, default=5)
    ap.add_argument("--sensitivity", default="1,5,15,30", help="block lengths in minutes")
    ap.add_argument("--fees-bps", default="0,7.5,10")
    ap.add_argument("--reps", type=int, default=2000)
    ap.add_argument("--seed", type=int, default=DEFAULT_SEED)
    a = ap.parse_args(argv)
    fees = [float(x) for x in a.fees_bps.split(",")]
    block_s = int(a.block_min * 60)
    sets = sorted(p.parent for p in a.results.glob("*/summary.json"))
    if not sets:
        raise SystemExit(f"no result sets under {a.results}")
    loaded = {p.name: load_set(p) for p in sets}
    order = sorted(loaded, key=set_order)
    if "headline" not in loaded:
        raise SystemExit("need a 'headline' set")
    results = {k: analyse_set(loaded[k], block_s, a.reference, fees, a.reps, a.seed) for k in order}
    for k in order:
        results[k]["at_limit"] = time_at_limit(loaded[k])
        results[k]["decomposition"] = decomposition(loaded[k])
    for k in order:
        if k != "headline":
            results[k]["ref_vs_headline"] = vs_headline(results, k, a.reference, a.reps, a.seed)
    sens_lens = [int(float(x) * 60) for x in a.sensitivity.split(",")]
    sens = sensitivity(loaded["headline"], sens_lens, a.reference, a.reps, a.seed)

    a.out.mkdir(parents=True, exist_ok=True)
    md = render_markdown(results, sens, a.reference, fees, block_s)
    (a.out / "results.md").write_text(md)
    js = {
        "reference": a.reference, "block_s": block_s, "fees_bps": fees, "reps": a.reps, "seed": a.seed,
        "sets": {
            k: {
                "live_hours": s["live_hours"], "n_blocks": s["n_blocks"], "config": s["config"],
                "per_model": {m: {key: _est_json(e) for key, e in r.items()} for m, r in s["per_model"].items()},
                "vs_ref": {m: {key: _est_json(e) for key, e in r.items()} for m, r in s["vs_ref"].items()},
                "time_at_limit": s["at_limit"],
                "pnl_decomposition_usdt": s["decomposition"],
                "reference_vs_headline": ({m: _est_json(e) for m, e in s["ref_vs_headline"].items()}
                                          if s.get("ref_vs_headline") else None),
                "outage_remark_usdt": {m: float(s["blocks"].sums["pnl_gap"][i].sum())
                                       for i, m in enumerate(r.model for r in loaded[k].runs)},
            }
            for k, s in results.items()
        },
        "block_sensitivity": {k: {str(L): _est_json(e) for L, e in v.items()} for k, v in sens.items()},
    }
    (a.out / "results.json").write_text(json.dumps(js, indent=1))

    plots.ratio_panels(
        {k: {**{m: v["qty_ratio"] for m, v in s["vs_ref"].items()},
             a.reference: Estimate(1.0, 1.0, 1.0, s["n_blocks"])} for k, s in results.items()},
        a.reference, "Filled quantity relative to the queue-aware reference", a.out / "fill_ratio.png")
    h = results["headline"]
    plots.markout_curve(
        [HORIZON_S[x] for x in HORIZONS],
        {m: [r[f"markout_{x}"] for x in HORIZONS] for m, r in h["per_model"].items()},
        "Markout after our fills, quantity-weighted (headline set)", a.out / "markout_curve.png")
    t_h, pnl, pos = _series(loaded["headline"])
    limit = float(h["config"]["inventory_limit"]) if h["config"]["inventory_limit"] else None
    plots.pnl_inventory(t_h, pnl, pos, limit, "Gross mark-to-mid PnL over live time, and inventory (headline set)",
                        a.out / "pnl_inventory.png")
    plots.sensitivity(sens, block_s, a.out / "block_sensitivity.png", "Key statistics vs bootstrap block length (headline set)")
    print(md)
    print(f"wrote {a.out}/results.md, results.json and 4 charts")


if __name__ == "__main__":
    main()
