//! Deterministic synthetic market data for tests (property tests, replay determinism).
//!
//! A seeded random walk of an always-uncrossed L2 book plus trades at or through the
//! touch. It is not a market model; it only has to exercise every code path. Rendered
//! two ways:
//! - [`synth_events`]: simulation events directly;
//! - [`synth_records`]: raw capture records in Binance's wire format, with realistic
//!   arrival delays (trades arrive later than depth), for end-to-end replay tests.

use std::collections::BTreeMap;

use crate::binance::{DepthUpdate, Level, Snapshot};
use crate::book::Book;
use crate::capture::{Kind, Record};
use crate::feed::SimEvent;
use crate::fill::TradeTick;
use crate::fixed::{Px, Qty, Side};

pub struct SynthParams {
    pub seed: u64,
    pub steps: usize,
    pub trades_per_step: u32,
    /// Percent chance per step of a book loss followed by a reset (in `synth_events`).
    pub loss_pct: u64,
}

/// xorshift64* — tiny, deterministic, good enough for test data.
struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed ^ 0x9E37_79B9_7F4A_7C15 | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, pct: u64) -> bool {
        self.below(100) < pct
    }
}

const TICK: i64 = 1_000_000; // 0.01 in 1e-8 units
const STEP_US: i64 = 100_000;
const T0_US: i64 = 1_797_328_800_000_000; // 2026-12-15T10:00Z

type Levels = BTreeMap<i64, i64>;

struct World {
    rng: Rng,
    mid: i64, // in ticks; bids ≤ mid, asks ≥ mid + 1
    bids: Levels,
    asks: Levels,
}

impl World {
    fn new(seed: u64) -> Self {
        let mut w = World {
            rng: Rng::new(seed),
            mid: 4_500_000,
            bids: Levels::new(),
            asks: Levels::new(),
        };
        for k in 0..5 {
            let (qb, qa) = (1 + w.rng.below(20) as i64, 1 + w.rng.below(20) as i64);
            w.bids.insert(w.mid - k, qb);
            w.asks.insert(w.mid + 1 + k, qa);
        }
        w
    }

    fn to_levels(m: &Levels) -> Vec<(Px, Qty)> {
        m.iter().map(|(&p, &q)| (Px(p * TICK), Qty(q))).collect()
    }

    fn book(&self, id: u64) -> Book {
        Book::from_snapshot(&Snapshot {
            last_update_id: id,
            bids: Self::to_levels(&self.bids),
            asks: Self::to_levels(&self.asks),
        })
    }

    fn trades(&mut self, t_from: i64, n: u32) -> Vec<TradeTick> {
        let mut out = Vec::new();
        for _ in 0..n {
            let side = if self.rng.chance(50) {
                Side::Bid
            } else {
                Side::Ask
            };
            let (book, best) = match side {
                Side::Bid => (&self.bids, self.bids.keys().next_back().copied()),
                Side::Ask => (&self.asks, self.asks.keys().next().copied()),
            };
            let Some(best) = best else { continue };
            let _ = book;
            let through = self.rng.chance(15);
            let px = match (side, through) {
                (Side::Bid, true) => best - 1,
                (Side::Ask, true) => best + 1,
                _ => best,
            };
            out.push(TradeTick {
                t_us: t_from + 1 + self.rng.below(STEP_US as u64 - 1) as i64,
                px: Px(px * TICK),
                qty: Qty(1 + self.rng.below(8) as i64),
                maker_side: side,
            });
        }
        out.sort_by_key(|t| t.t_us);
        out
    }

    /// Mutate the book; return the Binance-style diff (absolute sizes, 0 = removed).
    fn step(&mut self) -> (Vec<Level>, Vec<Level>) {
        let (old_b, old_a) = (self.bids.clone(), self.asks.clone());
        if self.rng.chance(20) {
            // Touch moves by one tick.
            self.mid += if self.rng.chance(50) { 1 } else { -1 };
            let m = self.mid;
            self.bids.retain(|&p, _| p <= m);
            self.asks.retain(|&p, _| p > m);
            if self.rng.chance(60) {
                self.bids.insert(m, 1 + self.rng.below(15) as i64);
            }
            if self.rng.chance(60) {
                self.asks.insert(m + 1, 1 + self.rng.below(15) as i64);
            }
        }
        for _ in 0..1 + self.rng.below(3) {
            let k = self.rng.below(5) as i64;
            let q = if self.rng.chance(20) {
                0
            } else {
                1 + self.rng.below(25) as i64
            };
            let (m, p) = if self.rng.chance(50) {
                (&mut self.bids, self.mid - k)
            } else {
                (&mut self.asks, self.mid + 1 + k)
            };
            if q == 0 {
                m.remove(&p);
            } else {
                m.insert(p, q);
            }
        }
        let diff = |old: &Levels, new: &Levels| {
            let mut v: Vec<(Px, Qty)> = new
                .iter()
                .filter(|(p, q)| old.get(p) != Some(q))
                .map(|(&p, &q)| (Px(p * TICK), Qty(q)))
                .collect();
            v.extend(
                old.keys()
                    .filter(|p| !new.contains_key(p))
                    .map(|&p| (Px(p * TICK), Qty::ZERO)),
            );
            v
        };
        (diff(&old_b, &self.bids), diff(&old_a, &self.asks))
    }
}

/// Simulation events: a reset, then per 100 ms step some trades and one depth update,
/// with an occasional book loss and reset.
pub fn synth_events(p: &SynthParams) -> Vec<SimEvent> {
    let mut w = World::new(p.seed);
    let mut id = 1000u64;
    let mut out = vec![SimEvent::BookReset {
        t: T0_US,
        book: Box::new(w.book(id)),
    }];
    for s in 0..p.steps {
        let t = T0_US + (s as i64 + 1) * STEP_US;
        for tick in w.trades(t - STEP_US, p.trades_per_step) {
            out.push(SimEvent::Trade { tick });
        }
        let (bids, asks) = w.step();
        out.push(SimEvent::Depth {
            t,
            upd: DepthUpdate {
                symbol: "SYN".into(),
                event_time: t,
                first_id: id + 1,
                last_id: id + 3,
                bids,
                asks,
            },
        });
        id += 3;
        if w.rng.chance(p.loss_pct) {
            out.push(SimEvent::BookLost { t });
            out.push(SimEvent::BookReset {
                t,
                book: Box::new(w.book(id)),
            });
        }
    }
    out
}

fn levels_json(v: &[(Px, Qty)]) -> String {
    let items: Vec<String> = v
        .iter()
        .map(|(p, q)| format!("[\"{p}\",\"{q}\"]"))
        .collect();
    format!("[{}]", items.join(","))
}

/// Raw capture records (wire format) for symbol `SYN`, as the recorder would write them:
/// file header, connect, a stale depth event that triggers buffering, the snapshot, then
/// depth (arriving 125 ms after `E`) and trades (arriving 250 ms after `T`), sorted by
/// arrival.
pub fn synth_records(p: &SynthParams) -> Vec<Record> {
    let mut w = World::new(p.seed);
    let mut id = 1000u64;
    let mut recs: Vec<(i64, Kind, u32, String)> = Vec::new();
    let t0_ns = T0_US * 1000;
    recs.push((t0_ns, Kind::Meta, 0, r#"{"type":"file_header","prev_file":null,"run_id":"synth","run":{"stream_url":"wss://x/stream?streams=syn@depth@100ms/syn@trade&timeUnit=MICROSECOND"}}"#.into()));
    recs.push((t0_ns + 1, Kind::Meta, 1, r#"{"type":"connect"}"#.into()));
    recs.push((
        t0_ns + 2_000_000,
        Kind::Ws,
        1,
        format!(r#"{{"stream":"syn@depth@100ms","data":{{"e":"depthUpdate","E":{T0_US},"s":"SYN","U":990,"u":1000,"b":[],"a":[]}}}}"#),
    ));
    let snap = format!(
        r#"SYN {{"lastUpdateId":{id},"bids":{},"asks":{}}}"#,
        levels_json(
            &World::to_levels(&w.bids)
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
        ),
        levels_json(&World::to_levels(&w.asks))
    );
    recs.push((t0_ns + 3_000_000, Kind::Snapshot, 1, snap));
    let mut trade_id = 1u64;
    for s in 0..p.steps {
        let t = T0_US + (s as i64 + 1) * STEP_US;
        for tick in w.trades(t - STEP_US, p.trades_per_step) {
            recs.push((
                (tick.t_us + 250_000) * 1000,
                Kind::Ws,
                1,
                format!(
                    r#"{{"stream":"syn@trade","data":{{"e":"trade","E":{0},"s":"SYN","t":{trade_id},"p":"{1}","q":"{2}","T":{0},"m":{3},"M":true}}}}"#,
                    tick.t_us,
                    tick.px,
                    tick.qty,
                    tick.maker_side == Side::Bid
                ),
            ));
            trade_id += 1;
        }
        let (bids, asks) = w.step();
        recs.push((
            (t + 125_000) * 1000,
            Kind::Ws,
            1,
            format!(
                r#"{{"stream":"syn@depth@100ms","data":{{"e":"depthUpdate","E":{t},"s":"SYN","U":{},"u":{},"b":{},"a":{}}}}}"#,
                id + 1,
                id + 3,
                levels_json(&bids),
                levels_json(&asks)
            ),
        ));
        id += 3;
    }
    // Stable sort keeps generation order for equal arrival times.
    recs.sort_by_key(|r| r.0);
    recs.into_iter()
        .enumerate()
        .map(|(i, (recv_ns, kind, conn, payload))| Record {
            recv_ns,
            mono_ns: (recv_ns - t0_ns) as u64,
            seq: i as u64,
            conn,
            kind,
            payload,
        })
        .collect()
}
