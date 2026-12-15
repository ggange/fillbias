//! From raw capture records to an ordered stream of simulation events for one symbol.
//!
//! 1. **Sync in arrival order.** Depth events go through [`BookSync`] exactly as the
//!    recorder did live. Only events the procedure *applies* reach the simulation.
//!    A completed sync emits a full [`SimEvent::BookReset`]; a gap, disconnect or new
//!    connection emits [`SimEvent::BookLost`].
//! 2. **Exchange-time ordering.** Trades and depth are separate streams with different
//!    delivery delays (on 2026-12-15, `recv − E` p50 was ≈125 ms for depth and ≈230–340 ms
//!    for trades, with a tail of seconds). A depth update with event time `E` already
//!    reflects trades with trade time `T ≤ E`. If we processed in arrival order, the
//!    queue model would see the size decrease first (as a "cancel") and then the trade
//!    again (as queue consumption), double-counting it. So events are merged in
//!    exchange time (`T` for trades, `E` for depth), trades first on ties, through a
//!    reorder buffer: an event is released once local receive time has passed its
//!    exchange time by `window_us`. Anything arriving later than that is processed at
//!    the last released time and counted as `late`.
//! 3. **Trade de-duplication** by trade ID (only IDs above the last one seen pass),
//!    which also covers any overlap across reconnects.
//! 4. **Losses and resets are barriers.** They are timed partly by local receive time
//!    (connect/disconnect) and partly by exchange time (last `E`), which differ by the
//!    clock offset. So their times are forced to be non-decreasing in arrival order
//!    (the "floor"), and they keep arrival order at equal times. Depth events applied
//!    after a reset are clamped to the floor, so none is ever ordered before its own
//!    reset. Trades timed before the floor are dropped: either the reset's book already
//!    reflects them, or they happened while we had no trustworthy book.
//!
//! Time unit: µs. Replay checks that the capture was recorded with
//! `timeUnit=MICROSECOND`.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use crate::binance::DepthUpdate;
use crate::book::Book;
use crate::capture::Record;
use crate::events::{CapEvent, meta_type, parse_record};
use crate::fill::TradeTick;
use crate::fixed::Side;
use crate::sync::{BookSync, SyncStep};

#[derive(Debug, Clone)]
pub enum SimEvent {
    BookReset { t: i64, book: Box<Book> },
    BookLost { t: i64 },
    Depth { t: i64, upd: DepthUpdate },
    Trade { tick: TradeTick },
}

impl SimEvent {
    pub fn t(&self) -> i64 {
        match self {
            SimEvent::BookReset { t, .. }
            | SimEvent::BookLost { t }
            | SimEvent::Depth { t, .. } => *t,
            SimEvent::Trade { tick } => tick.t_us,
        }
    }
    /// Tie-break at equal time: a loss/reset first (a reset at `t` means "the book is
    /// valid as of `t`", so anything else stamped `t` belongs after it; barriers keep
    /// arrival order among themselves via the push sequence), then trades, then the
    /// depth update that reflects them.
    fn prio(&self) -> u8 {
        match self {
            SimEvent::BookReset { .. } | SimEvent::BookLost { .. } => 0,
            SimEvent::Trade { .. } => 1,
            SimEvent::Depth { .. } => 2,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FeedStats {
    pub records: u64,
    pub unparseable: u64,
    pub depth_applied: u64,
    pub trades: u64,
    pub duplicate_trades: u64,
    pub resets: u64,
    pub losses: u64,
    pub gaps: u64,
    /// Events that arrived after the reorder window had already moved past them.
    pub late: u64,
    /// Applied depth events timed before the latest reset, moved up to it.
    pub depth_clamped_to_reset: u64,
    /// Trades timed before the latest loss/reset, dropped.
    pub trades_before_reset: u64,
    pub max_lateness_us: i64,
}

struct Heaped {
    key: (i64, u8, u64),
    ev: SimEvent,
}
impl PartialEq for Heaped {
    fn eq(&self, o: &Self) -> bool {
        self.key == o.key
    }
}
impl Eq for Heaped {}
impl PartialOrd for Heaped {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Heaped {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.key.cmp(&o.key)
    }
}

pub struct Feed {
    symbol: String,
    window_us: i64,
    sync: BookSync,
    last_trade_id: Option<u64>,
    /// Max depth `E` seen on the current connection (time stamp for a BookReset).
    last_depth_e: i64,
    heap: BinaryHeap<Reverse<Heaped>>,
    push_seq: u64,
    released_t: i64,
    /// Time of the latest loss/reset barrier.
    floor_t: i64,
    pub stats: FeedStats,
}

impl Feed {
    pub fn new(symbol: &str, window_us: i64) -> Self {
        Feed {
            symbol: symbol.to_owned(),
            window_us,
            sync: BookSync::new(),
            last_trade_id: None,
            last_depth_e: i64::MIN,
            heap: BinaryHeap::new(),
            push_seq: 0,
            released_t: i64::MIN,
            floor_t: i64::MIN,
            stats: FeedStats::default(),
        }
    }

    fn push(&mut self, ev: SimEvent) {
        let key = (ev.t(), ev.prio(), self.push_seq);
        self.push_seq += 1;
        self.heap.push(Reverse(Heaped { key, ev }));
    }

    fn release_until(&mut self, watermark: i64, out: &mut Vec<SimEvent>) {
        while let Some(Reverse(top)) = self.heap.peek() {
            if top.key.0 > watermark {
                break;
            }
            let Reverse(h) = self.heap.pop().expect("peeked");
            out.push(self.stamp_release(h.ev));
        }
    }

    /// Enforce non-decreasing time on the way out; count and clamp late events.
    fn stamp_release(&mut self, mut ev: SimEvent) -> SimEvent {
        let t = ev.t();
        if t < self.released_t {
            self.stats.late += 1;
            self.stats.max_lateness_us = self.stats.max_lateness_us.max(self.released_t - t);
            let r = self.released_t;
            match &mut ev {
                SimEvent::BookReset { t, .. }
                | SimEvent::BookLost { t }
                | SimEvent::Depth { t, .. } => *t = r,
                SimEvent::Trade { tick } => tick.t_us = r,
            }
        } else {
            self.released_t = t;
        }
        ev
    }

    /// A loss/reset barrier at `t` or the previous barrier, whichever is later.
    fn barrier(&mut self, t: i64) -> i64 {
        self.floor_t = self.floor_t.max(t);
        self.floor_t
    }

    fn lose(&mut self, t: i64) {
        self.sync.reset();
        self.last_depth_e = i64::MIN;
        self.stats.losses += 1;
        let t = self.barrier(t);
        self.push(SimEvent::BookLost { t });
    }

    /// Feed one capture record; released events are appended to `out`.
    pub fn push_record(&mut self, rec: &Record, out: &mut Vec<SimEvent>) {
        self.stats.records += 1;
        let recv_us = rec.recv_ns / 1000;
        let ev = match parse_record(rec) {
            Ok(ev) => ev,
            Err(_) => {
                self.stats.unparseable += 1;
                return;
            }
        };
        match ev {
            CapEvent::Meta(m) => match meta_type(&m) {
                // A new run or connection: the old stream is over.
                "file_header" if m["prev_file"].is_null() => self.lose(recv_us),
                "connect" | "disconnect" => self.lose(recv_us),
                _ => {}
            },
            CapEvent::Depth(d) if d.symbol == self.symbol => {
                let t = d.event_time;
                self.last_depth_e = self.last_depth_e.max(t);
                match self.sync.on_depth(d.clone()) {
                    SyncStep::Applied => {
                        self.stats.depth_applied += 1;
                        if t < self.floor_t {
                            self.stats.depth_clamped_to_reset += 1;
                        }
                        let t = t.max(self.floor_t);
                        self.push(SimEvent::Depth { t, upd: d });
                    }
                    SyncStep::Gap { .. } => {
                        self.stats.gaps += 1;
                        self.stats.losses += 1;
                        let t = self.barrier(t);
                        self.push(SimEvent::BookLost { t });
                    }
                    _ => {}
                }
            }
            CapEvent::Snapshot { symbol, snapshot } if symbol == self.symbol => {
                match self.sync.on_snapshot(&snapshot) {
                    SyncStep::Synced { .. } => {
                        self.stats.resets += 1;
                        let book = Box::new(self.sync.book().expect("live").clone());
                        let t = if self.last_depth_e == i64::MIN {
                            recv_us
                        } else {
                            self.last_depth_e
                        };
                        let t = self.barrier(t);
                        self.push(SimEvent::BookReset { t, book });
                    }
                    SyncStep::Gap { .. } => {
                        self.stats.gaps += 1;
                    }
                    _ => {}
                }
            }
            CapEvent::Trade(tr) if tr.symbol == self.symbol => {
                if self.last_trade_id.is_some_and(|l| tr.id <= l) {
                    self.stats.duplicate_trades += 1;
                } else if tr.trade_time < self.floor_t {
                    self.last_trade_id = Some(tr.id);
                    self.stats.trades_before_reset += 1;
                } else {
                    self.last_trade_id = Some(tr.id);
                    self.stats.trades += 1;
                    self.push(SimEvent::Trade {
                        tick: TradeTick {
                            t_us: tr.trade_time,
                            px: tr.px,
                            qty: tr.qty,
                            maker_side: if tr.buyer_is_maker {
                                Side::Bid
                            } else {
                                Side::Ask
                            },
                        },
                    });
                }
            }
            _ => {}
        }
        self.release_until(recv_us - self.window_us, out);
    }

    /// End of input: release everything left, in order.
    pub fn finish(&mut self, out: &mut Vec<SimEvent>) {
        self.release_until(i64::MAX, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::Kind;

    fn rec(recv_ms: i64, kind: Kind, payload: &str) -> Record {
        Record {
            recv_ns: recv_ms * 1_000_000,
            mono_ns: 0,
            seq: 0,
            conn: 1,
            kind,
            payload: payload.into(),
        }
    }
    fn depth(e_ms: i64, first: u64, last: u64, bid: &str) -> String {
        format!(
            r#"{{"stream":"x@depth@100ms","data":{{"e":"depthUpdate","E":{},"s":"X","U":{first},"u":{last},"b":[["{bid}","1"]],"a":[]}}}}"#,
            e_ms * 1000
        )
    }
    fn trade(t_ms: i64, id: u64) -> String {
        format!(
            r#"{{"stream":"x@trade","data":{{"e":"trade","E":{0},"s":"X","t":{id},"p":"100","q":"1","T":{0},"m":true,"M":true}}}}"#,
            t_ms * 1000
        )
    }
    const SNAP: &str = r#"X {"lastUpdateId":10,"bids":[["100","5"]],"asks":[["101","5"]]}"#;

    #[test]
    fn late_trade_is_moved_before_the_depth_that_reflects_it() {
        let mut f = Feed::new("X", 10_000_000);
        let mut out = Vec::new();
        f.push_record(&rec(1000, Kind::Ws, &depth(900, 9, 10, "100")), &mut out);
        f.push_record(&rec(1001, Kind::Snapshot, SNAP), &mut out);
        // Depth E=1200 arrives first; the trade at T=1150 arrives 300 ms later.
        f.push_record(&rec(1300, Kind::Ws, &depth(1200, 11, 11, "100")), &mut out);
        f.push_record(&rec(1600, Kind::Ws, &trade(1150, 7)), &mut out);
        f.push_record(&rec(1700, Kind::Ws, &trade(1150, 7)), &mut out); // duplicate
        f.finish(&mut out);
        let kinds: Vec<_> = out
            .iter()
            .map(|e| match e {
                SimEvent::BookReset { .. } => "reset",
                SimEvent::BookLost { .. } => "lost",
                SimEvent::Depth { .. } => "depth",
                SimEvent::Trade { .. } => "trade",
            })
            .collect();
        assert_eq!(kinds, ["reset", "trade", "depth"]);
        assert_eq!(f.stats.duplicate_trades, 1);
        assert_eq!(f.stats.late, 0);
        assert!(out.windows(2).all(|w| w[0].t() <= w[1].t()));
    }

    #[test]
    fn events_later_than_window_are_clamped_and_counted() {
        let mut f = Feed::new("X", 1_000); // 1 ms window
        let mut out = Vec::new();
        f.push_record(&rec(1000, Kind::Ws, &depth(900, 9, 10, "100")), &mut out);
        f.push_record(&rec(1001, Kind::Snapshot, SNAP), &mut out);
        f.push_record(&rec(1300, Kind::Ws, &depth(1200, 11, 11, "100")), &mut out);
        f.push_record(&rec(2000, Kind::Ws, &trade(1150, 7)), &mut out);
        f.finish(&mut out);
        assert_eq!(f.stats.late, 1);
        assert_eq!(f.stats.max_lateness_us, 50_000);
        assert!(out.windows(2).all(|w| w[0].t() <= w[1].t()));
    }

    #[test]
    fn reset_is_never_ordered_before_the_preceding_loss() {
        // Connect is stamped by local time 1000 ms; the depth events' exchange times
        // are a few ms earlier (clock offset). The reset must still follow the loss,
        // and the first live depth must follow the reset.
        let mut f = Feed::new("X", 10_000_000);
        let mut out = Vec::new();
        f.push_record(&rec(1000, Kind::Meta, r#"{"type":"connect"}"#), &mut out);
        f.push_record(&rec(1100, Kind::Ws, &depth(996, 9, 10, "100")), &mut out);
        f.push_record(&rec(1200, Kind::Snapshot, SNAP), &mut out);
        f.push_record(&rec(1300, Kind::Ws, &depth(998, 11, 11, "100")), &mut out);
        f.push_record(&rec(1400, Kind::Ws, &trade(997, 7)), &mut out);
        f.finish(&mut out);
        let kinds: Vec<_> = out
            .iter()
            .map(|e| match e {
                SimEvent::BookReset { .. } => "reset",
                SimEvent::BookLost { .. } => "lost",
                SimEvent::Depth { .. } => "depth",
                SimEvent::Trade { .. } => "trade",
            })
            .collect();
        assert_eq!(kinds, ["lost", "reset", "depth"]);
        assert_eq!(f.stats.depth_clamped_to_reset, 1);
        assert_eq!(f.stats.trades_before_reset, 1);
        assert!(out.windows(2).all(|w| w[0].t() <= w[1].t()));
    }

    #[test]
    fn disconnect_emits_loss() {
        let mut f = Feed::new("X", 0);
        let mut out = Vec::new();
        f.push_record(&rec(1000, Kind::Ws, &depth(900, 9, 10, "100")), &mut out);
        f.push_record(&rec(1001, Kind::Snapshot, SNAP), &mut out);
        f.push_record(
            &rec(1100, Kind::Meta, r#"{"type":"disconnect","reason":"x"}"#),
            &mut out,
        );
        f.finish(&mut out);
        assert!(matches!(out.last(), Some(SimEvent::BookLost { .. })));
    }
}
