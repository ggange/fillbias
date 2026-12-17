//! Lockstep simulation: one shared book, N independent runs (strategy + fill model +
//! accounting), fed the same ordered [`SimEvent`]s.
//!
//! Running all models in one pass guarantees they see identical events and keeps memory
//! flat. Everything here is deterministic: no hash-map iteration, no wall clock, no
//! randomness. Time is exchange time in µs.
//!
//! Per event:
//! 1. each run applies its pending (latency-delayed) actions due by the event's time;
//! 2. the event is applied:
//!    - `Trade`: added to the per-level traded volume, then offered to each run's fill
//!      model; fills are booked at the current mid;
//!    - `Depth`: per-level changes (old → new size, plus trades seen since the previous
//!      depth event) are computed, the shared book is updated, each run updates its
//!      queue estimates and re-quotes; the traded-volume accumulator is cleared, because
//!      this depth event reflects every trade at or before its time;
//!    - `BookReset` / `BookLost`: start or stop quoting.
//! 3. The mid (as best bid + best ask, exact) is logged whenever it changes, with a
//!    `None` while the book is lost, for markouts afterwards.

use std::collections::BTreeMap;

use crate::book::Book;
use crate::feed::SimEvent;
use crate::fill::LevelChange;
use crate::fixed::{Px, Qty, Side};
use crate::strategy::{Fill, Run, mid_x2};

/// Markout horizons, µs: 100 ms, 1 s, 5 s, 30 s.
pub const HORIZONS_US: [i64; 4] = [100_000, 1_000_000, 5_000_000, 30_000_000];
pub const HORIZON_NAMES: [&str; 4] = ["100ms", "1s", "5s", "30s"];

pub struct Sim {
    book: Book,
    live: bool,
    traded_since: BTreeMap<(u8, Px), i64>,
    pub runs: Vec<Run>,
    /// (t, best bid + best ask) at every change; `None` while the book is lost.
    mids: Vec<(i64, Option<i64>)>,
    live_since: Option<i64>,
    pub live_intervals: Vec<(i64, i64)>,
    last_t: i64,
}

fn side_key(s: Side) -> u8 {
    match s {
        Side::Bid => 0,
        Side::Ask => 1,
    }
}

impl Sim {
    pub fn new(runs: Vec<Run>) -> Self {
        Sim {
            book: Book::default(),
            live: false,
            traded_since: BTreeMap::new(),
            runs,
            mids: Vec::new(),
            live_since: None,
            live_intervals: Vec::new(),
            last_t: i64::MIN,
        }
    }

    fn log_mid(&mut self, t: i64) {
        let m = if self.live { mid_x2(&self.book) } else { None };
        if self.mids.last().map(|x| x.1) != Some(m) {
            self.mids.push((t, m));
        }
    }

    pub fn on_event(&mut self, ev: SimEvent) {
        let t = ev.t();
        debug_assert!(t >= self.last_t, "events must be time-ordered");
        self.last_t = t;
        for r in &mut self.runs {
            r.advance(t, &self.book);
        }
        match ev {
            SimEvent::BookReset { book, .. } => {
                self.book = *book;
                self.live = true;
                self.traded_since.clear();
                self.live_since.get_or_insert(t);
                for r in &mut self.runs {
                    r.decide(t, &self.book);
                }
            }
            SimEvent::BookLost { .. } => {
                if self.live {
                    self.live = false;
                    if let Some(s) = self.live_since.take() {
                        self.live_intervals.push((s, t));
                    }
                    for r in &mut self.runs {
                        r.pull_all();
                    }
                }
            }
            SimEvent::Trade { tick } => {
                if !self.live {
                    return;
                }
                *self
                    .traded_since
                    .entry((side_key(tick.maker_side), tick.px))
                    .or_default() += tick.qty.0;
                for r in &mut self.runs {
                    r.on_trade(&tick, &self.book);
                }
            }
            SimEvent::Depth { upd, .. } => {
                if !self.live {
                    return;
                }
                let mut changes = Vec::with_capacity(upd.bids.len() + upd.asks.len());
                for (side, levels) in [(Side::Bid, &upd.bids), (Side::Ask, &upd.asks)] {
                    for &(px, new) in levels {
                        let traded = self
                            .traded_since
                            .get(&(side_key(side), px))
                            .copied()
                            .unwrap_or(0);
                        changes.push(LevelChange {
                            side,
                            px,
                            old: self.book.qty_at(side, px),
                            new,
                            traded_since: Qty(traded),
                        });
                    }
                }
                self.book.apply(&upd);
                self.traded_since.clear();
                for r in &mut self.runs {
                    r.on_level_changes(t, &changes, &self.book);
                }
            }
        }
        self.log_mid(t);
    }

    pub fn finish(mut self) -> SimOutput {
        if let Some(s) = self.live_since.take() {
            self.live_intervals.push((s, self.last_t));
        }
        let mids = MidSeries::new(self.mids, self.last_t);
        let runs = self
            .runs
            .into_iter()
            .map(|r| {
                let rows = r.fills.iter().map(|f| FillRow::new(f, &mids)).collect();
                RunOutput { run: r, rows }
            })
            .collect();
        SimOutput {
            runs,
            mids,
            live_intervals: self.live_intervals,
        }
    }
}

/// Piecewise-constant mid series with as-of lookup.
pub struct MidSeries {
    pts: Vec<(i64, Option<i64>)>,
    /// Prefix count of `None` points, for "was the book lost in (a, b]?" queries.
    none_before: Vec<u32>,
    end: i64,
}

impl MidSeries {
    fn new(pts: Vec<(i64, Option<i64>)>, end: i64) -> Self {
        let mut none_before = Vec::with_capacity(pts.len() + 1);
        let mut c = 0;
        none_before.push(0);
        for p in &pts {
            c += u32::from(p.1.is_none());
            none_before.push(c);
        }
        MidSeries {
            pts,
            none_before,
            end,
        }
    }

    /// Mid (×2) in force at time `t`, if the book was live at `t`.
    pub fn at(&self, t: i64) -> Option<i64> {
        let i = self.pts.partition_point(|p| p.0 <= t);
        if i == 0 { None } else { self.pts[i - 1].1 }
    }

    /// Last mid (×2) seen while the book was live. A capture that ends with a clean
    /// shutdown ends unsynced, so `at(end)` is `None`; this is the price to mark to then.
    pub fn last_live(&self) -> Option<i64> {
        self.pts.iter().rev().find_map(|p| p.1)
    }

    /// Mid (×2) at `t + h`, only if data extends that far and the book stayed live
    /// throughout `(t, t + h]`.
    pub fn markout_mid(&self, t: i64, h: i64) -> Option<i64> {
        let target = t + h;
        if target > self.end {
            return None;
        }
        let a = self.pts.partition_point(|p| p.0 <= t);
        let b = self.pts.partition_point(|p| p.0 <= target);
        if self.none_before[b] != self.none_before[a] {
            return None;
        }
        self.at(target)
    }

    /// Samples on a fixed grid (for PnL / inventory charts): `(t, mid_x2)`.
    pub fn sample(&self, step_us: i64) -> Vec<(i64, Option<i64>)> {
        let Some(&(start, _)) = self.pts.first() else {
            return Vec::new();
        };
        let start = start.div_euclid(step_us) * step_us + step_us;
        (0..)
            .map(|k| start + k * step_us)
            .take_while(|&t| t <= self.end)
            .map(|t| (t, self.at(t)))
            .collect()
    }
}

/// A fill plus the quantities the analysis needs, in bps of the fill price.
/// Sign convention: positive = good for us (we bought below / sold above the mid).
#[derive(Debug, Clone, PartialEq)]
pub struct FillRow {
    pub fill: Fill,
    /// Mid at fill time vs fill price ("spread captured", at most half the spread).
    pub spread_captured_bps: Option<f64>,
    /// Quoted spread (best ask − best bid) at fill time, bps of the mid.
    pub book_spread_bps: Option<f64>,
    /// Mid at t + h vs fill price, for each of [`HORIZONS_US`]. Negative = adverse.
    pub markout_bps: [Option<f64>; 4],
}

fn signed_bps(side: Side, px: Px, mid_x2: i64) -> f64 {
    let p = px.0 as f64;
    let m = mid_x2 as f64 / 2.0;
    let d = match side {
        Side::Bid => m - p,
        Side::Ask => p - m,
    };
    d / p * 1e4
}

impl FillRow {
    fn new(f: &Fill, mids: &MidSeries) -> Self {
        FillRow {
            fill: f.clone(),
            spread_captured_bps: f.mid_x2.map(|m| signed_bps(f.side, f.px, m)),
            book_spread_bps: f
                .book_spread
                .zip(f.mid_x2)
                .map(|(s, m)| crate::book::spread_bps(s, m)),
            markout_bps: HORIZONS_US.map(|h| {
                mids.markout_mid(f.t_us, h)
                    .map(|m| signed_bps(f.side, f.px, m))
            }),
        }
    }
}

/// Gross PnL split into what was captured at the fill and what the mid did afterwards:
/// `sum(s q (m_T - p)) = sum(s q (m_i - p)) + sum(s q (m_T - m_i))`.
///
/// Exact: every term is kept doubled (`mid_x2`), in 1e-16 quote units. A fill with no
/// mid at fill time (one side of the book empty) books all of its PnL in `mid_move`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PnlParts {
    /// `2 * sum(s_i q_i (m_i - p_i))`.
    pub spread_x2: i128,
    /// `2 * sum(s_i q_i (m_T - m_i))`.
    pub mid_move_x2: i128,
    /// Fees paid, 1e-16 quote units (not doubled).
    pub fees: i128,
}

impl PnlParts {
    pub fn new(fills: &[Fill], mid_x2_end: i64) -> Self {
        let mut p = PnlParts {
            spread_x2: 0,
            mid_move_x2: 0,
            fees: 0,
        };
        for f in fills {
            let s: i128 = match f.side {
                Side::Bid => 1,
                Side::Ask => -1,
            };
            let q = i128::from(f.qty.0);
            let px_x2 = 2 * i128::from(f.px.0);
            let m_i = f.mid_x2.map_or(px_x2, i128::from);
            p.spread_x2 += s * q * (m_i - px_x2);
            p.mid_move_x2 += s * q * (i128::from(mid_x2_end) - m_i);
            p.fees += f.fee_e16;
        }
        p
    }
}

pub struct RunOutput {
    pub run: Run,
    pub rows: Vec<FillRow>,
}

pub struct SimOutput {
    pub runs: Vec<RunOutput>,
    pub mids: MidSeries,
    pub live_intervals: Vec<(i64, i64)>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fill::ModelKind;
    use crate::strategy::ProbeConfig;
    use crate::synth::{SynthParams, synth_events};
    use proptest::prelude::*;

    fn runs(cfg: &ProbeConfig) -> Vec<Run> {
        ModelKind::ALL
            .into_iter()
            .map(|m| Run::new(m.name(), cfg.clone(), m.build()))
            .collect()
    }

    fn filled_by_order(r: &RunOutput) -> BTreeMap<u64, i64> {
        let mut m = BTreeMap::new();
        for row in &r.rows {
            *m.entry(row.fill.order_id).or_default() += row.fill.qty.0;
        }
        m
    }

    #[test]
    fn mid_series_markouts_respect_gaps() {
        let s = MidSeries::new(
            vec![(0, Some(200)), (10, Some(202)), (20, None), (30, Some(210))],
            100,
        );
        assert_eq!(s.at(5), Some(200));
        assert_eq!(s.markout_mid(0, 5), Some(200));
        assert_eq!(s.markout_mid(0, 15), Some(202));
        assert_eq!(s.markout_mid(0, 25), None, "book lost in between");
        assert_eq!(s.markout_mid(30, 50), Some(210));
        assert_eq!(s.markout_mid(30, 80), None, "beyond end of data");
        assert_eq!(s.last_live(), Some(210));
    }

    #[test]
    fn last_live_skips_a_final_unsynced_point() {
        let s = MidSeries::new(vec![(0, Some(200)), (10, Some(202)), (20, None)], 30);
        assert_eq!(s.at(30), None, "capture ends unsynced (clean shutdown)");
        assert_eq!(s.last_live(), Some(202));
        assert_eq!(MidSeries::new(vec![], 0).last_live(), None);
    }

    #[test]
    fn markout_sign_convention() {
        // Bought at 100 with mid 100.5 later: +50 bps good. Sold at 100, mid 100.5: adverse.
        assert!((signed_bps(Side::Bid, Px(100), 201) - 50.0).abs() < 1e-9);
        assert!((signed_bps(Side::Ask, Px(100), 201) + 50.0).abs() < 1e-9);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]
        /// With the inventory limit off and no requote on fill, every model sees the same
        /// order lifecycle, so per order:
        /// through ≤ queue-behind ≤ queue-prop ≤ queue-ahead ≤ touch.
        #[test]
        fn fill_models_are_nested(seed in any::<u64>(), steps in 20usize..300, trade_rate in 1u32..6) {
            let cfg = ProbeConfig {
                size: Qty(3),
                inventory_limit: None,
                latency_us: 0,
                requote_on_fill: false,
                fee_mbp: 0,
            };
            let mut sim = Sim::new(runs(&cfg));
            for ev in synth_events(&SynthParams { seed, steps, trades_per_step: trade_rate, loss_pct: 2 }) {
                sim.on_event(ev);
            }
            let out = sim.finish();
            // Same lifecycle: same number of orders placed in every run.
            let placed: Vec<u64> = out.runs.iter().map(|r| r.run.orders_placed).collect();
            prop_assert!(placed.windows(2).all(|w| w[0] == w[1]), "placed differ: {:?}", placed);
            let names: Vec<String> = out.runs.iter().map(|r| r.run.model_name()).collect();
            prop_assert_eq!(&names, &["touch", "queue-ahead", "queue-prop", "queue-behind", "through"]);
            let f: Vec<_> = out.runs.iter().map(filled_by_order).collect();
            let ids: std::collections::BTreeSet<u64> = f.iter().flat_map(|m| m.keys().copied()).collect();
            for id in ids {
                let q: Vec<i64> = f.iter().map(|m| m.get(&id).copied().unwrap_or(0)).collect();
                // q = [touch, ahead, prop, behind, through]
                prop_assert!(q[4] <= q[3] && q[3] <= q[2] && q[2] <= q[1] && q[1] <= q[0],
                    "order {}: {:?}", id, q);
            }
        }

        /// R5.7: spread captured + mid move − fees equals cash + inventory marked at the
        /// final mid, exactly.
        #[test]
        fn pnl_decomposition_reconciles(seed in any::<u64>()) {
            let cfg = ProbeConfig {
                size: Qty(3),
                inventory_limit: None,
                latency_us: 0,
                requote_on_fill: true,
                fee_mbp: 750,
            };
            let mut sim = Sim::new(runs(&cfg));
            for ev in synth_events(&SynthParams { seed, steps: 200, trades_per_step: 3, loss_pct: 0 }) {
                sim.on_event(ev);
            }
            let out = sim.finish();
            // The identity holds for any mark price. Mark to the last two-sided mid, as
            // replay does: a synthetic book can end with one side empty, so `at(end)` may
            // be None even without losses.
            let m_t = out.mids.last_live();
            prop_assert!(m_t.is_some(), "the book had a two-sided mid at some point");
            let m_t = m_t.unwrap();
            prop_assert!(out.runs.iter().any(|r| !r.run.fills.is_empty()));
            for r in &out.runs {
                let p = PnlParts::new(&r.run.fills, m_t);
                let a = &r.run.acct;
                let mtm_x2 = 2 * a.cash_e16 + i128::from(a.position) * i128::from(m_t);
                prop_assert_eq!(p.spread_x2 + p.mid_move_x2 - 2 * p.fees, mtm_x2);
                prop_assert_eq!(p.fees, a.fees_e16);
            }
        }

        /// Accounting state equals an independent recomputation from the fill list.
        #[test]
        fn run_accounting_reconciles(seed in any::<u64>(), limit in prop::option::of(3i64..12)) {
            let cfg = ProbeConfig {
                size: Qty(3),
                inventory_limit: limit.map(Qty),
                latency_us: 0,
                requote_on_fill: true,
                fee_mbp: 750,
            };
            let mut sim = Sim::new(runs(&cfg));
            for ev in synth_events(&SynthParams { seed, steps: 200, trades_per_step: 3, loss_pct: 2 }) {
                sim.on_event(ev);
            }
            for r in sim.finish().runs {
                let mut pos = 0i64;
                let mut cash = 0i128;
                for row in &r.rows {
                    let f = &row.fill;
                    let n = f.px.notional(f.qty);
                    match f.side { Side::Bid => { pos += f.qty.0; cash -= n } Side::Ask => { pos -= f.qty.0; cash += n } }
                    cash -= crate::accounting::fee_e16(f.px, f.qty, cfg.fee_mbp);
                    prop_assert_eq!(f.position_after, pos);
                    if let Some(l) = limit {
                        // Limit can be exceeded by at most one order's size in flight.
                        prop_assert!(pos.abs() <= l + 3, "pos {} limit {}", pos, l);
                    }
                }
                prop_assert_eq!(r.run.acct.position, pos);
                prop_assert_eq!(r.run.acct.cash_e16, cash);
            }
        }
    }

    #[test]
    fn requote_waits_for_the_book_to_update() {
        // Touch model, requote on fill. A sweep of 4 prints at our bid with no depth
        // update in between fills us once, not 4 times. After the depth update that
        // reflects the sweep, we re-join (new order, back of the queue) and can fill again.
        let cfg = ProbeConfig {
            size: Qty(3),
            inventory_limit: None,
            latency_us: 0,
            requote_on_fill: true,
            fee_mbp: 0,
        };
        let mut sim = Sim::new(vec![Run::new("t".into(), cfg, ModelKind::Touch.build())]);
        let book = Book::from_snapshot(&crate::binance::Snapshot {
            last_update_id: 1,
            bids: vec![(Px(100), Qty(20))],
            asks: vec![(Px(101), Qty(10))],
        });
        sim.on_event(SimEvent::BookReset {
            t: 0,
            book: Box::new(book),
        });
        let hit = |t| SimEvent::Trade {
            tick: crate::fill::TradeTick {
                t_us: t,
                px: Px(100),
                qty: Qty(3),
                maker_side: Side::Bid,
            },
        };
        for t in 1..=4 {
            sim.on_event(hit(t));
        }
        // Depth reflecting the sweep: bid level 20 → 8.
        sim.on_event(SimEvent::Depth {
            t: 5,
            upd: crate::binance::DepthUpdate {
                symbol: "X".into(),
                event_time: 5,
                first_id: 2,
                last_id: 2,
                bids: vec![(Px(100), Qty(8))],
                asks: vec![],
            },
        });
        sim.on_event(hit(6));
        let out = sim.finish();
        let r = &out.runs[0];
        let ids: Vec<u64> = r.rows.iter().map(|x| x.fill.order_id).collect();
        assert_eq!(
            ids.len(),
            2,
            "one fill per book state, not per print: {ids:?}"
        );
        assert!(ids[0] < ids[1], "second fill is a new order");
        assert_eq!(r.run.acct.position, 6);
    }
}

#[cfg(test)]
mod non_vacuous {
    use super::*;
    use crate::fill::ModelKind;
    use crate::strategy::ProbeConfig;
    use crate::synth::{SynthParams, synth_events};

    /// Guards the nesting property test against passing vacuously: on a long synthetic
    /// run the models must actually differ, strictly, in total filled quantity.
    #[test]
    fn models_differ_on_synthetic_data() {
        let cfg = ProbeConfig {
            size: Qty(3),
            inventory_limit: None,
            latency_us: 0,
            requote_on_fill: false,
            fee_mbp: 0,
        };
        let runs = ModelKind::ALL
            .into_iter()
            .map(|m| Run::new(m.name(), cfg.clone(), m.build()))
            .collect();
        let mut sim = Sim::new(runs);
        for ev in synth_events(&SynthParams {
            seed: 7,
            steps: 3000,
            trades_per_step: 4,
            loss_pct: 0,
        }) {
            sim.on_event(ev);
        }
        let out = sim.finish();
        let filled: Vec<i64> = out
            .runs
            .iter()
            .map(|r| r.rows.iter().map(|x| x.fill.qty.0).sum())
            .collect();
        eprintln!("filled [touch, ahead, prop, behind, through] = {filled:?}");
        assert!(filled[4] > 0);
        assert!(filled[0] > filled[2] && filled[2] > filled[4], "{filled:?}");
        assert!(
            filled[1] >= filled[2] && filled[2] >= filled[3],
            "{filled:?}"
        );
        assert!(
            filled[1] > filled[3],
            "cancel allocation must matter: {filled:?}"
        );
        // No book losses here: every fill more than 1 s before the end has a markout.
        let with_1s = out.runs[0]
            .rows
            .iter()
            .filter(|r| r.markout_bps[1].is_some())
            .count();
        eprintln!(
            "fills with a 1 s markout: {with_1s} / {}",
            out.runs[0].rows.len()
        );
        let end = out.runs[0].rows.iter().map(|r| r.fill.t_us).max().unwrap();
        let eligible = out.runs[0]
            .rows
            .iter()
            .filter(|r| r.fill.t_us + 1_000_000 <= end)
            .count();
        assert!(with_1s >= eligible, "{with_1s} < {eligible}");
    }
}
