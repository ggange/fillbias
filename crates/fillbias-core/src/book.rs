//! A price-level (L2) order book.
//!
//! Two `BTreeMap<Px, Qty>`s, one per side. A sorted map makes "best bid / best ask"
//! and "what is displayed at price P" trivial and deterministic to iterate, which
//! matters more here than raw speed: we process ~10 depth updates/s, and replay
//! must produce byte-identical output on every run.
//!
//! The book applies levels; it does *not* decide whether an update may be applied.
//! Sequencing (snapshot vs. diff IDs, gaps) is `sync::BookSync`'s job.

use std::collections::BTreeMap;

use crate::binance::{DepthUpdate, Level, Snapshot};
use crate::fixed::{Px, Qty, Side};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Book {
    bids: BTreeMap<Px, Qty>,
    asks: BTreeMap<Px, Qty>,
    /// Update ID of the last applied event (or the snapshot's `lastUpdateId`).
    update_id: u64,
}

impl Book {
    pub fn from_snapshot(snap: &Snapshot) -> Self {
        let mut b = Book {
            update_id: snap.last_update_id,
            ..Book::default()
        };
        set_levels(&mut b.bids, &snap.bids);
        set_levels(&mut b.asks, &snap.asks);
        b
    }

    /// Set every level in the event to its new absolute quantity (0 ⇒ remove),
    /// then advance the update ID to the event's `u`.
    pub fn apply(&mut self, upd: &DepthUpdate) {
        set_levels(&mut self.bids, &upd.bids);
        set_levels(&mut self.asks, &upd.asks);
        self.update_id = upd.last_id;
    }

    pub fn update_id(&self) -> u64 {
        self.update_id
    }

    pub fn best_bid(&self) -> Option<Level> {
        self.bids.iter().next_back().map(|(p, q)| (*p, *q))
    }

    pub fn best_ask(&self) -> Option<Level> {
        self.asks.iter().next().map(|(p, q)| (*p, *q))
    }

    /// Displayed quantity at `px` on `side` (zero if the level is absent).
    pub fn qty_at(&self, side: Side, px: Px) -> Qty {
        let m = match side {
            Side::Bid => &self.bids,
            Side::Ask => &self.asks,
        };
        m.get(&px).copied().unwrap_or(Qty::ZERO)
    }

    /// Quoted spread in bps of the mid: `10000 * (a - b) / ((a + b) / 2)`.
    pub fn spread_bps(&self) -> Option<f64> {
        let (b, a) = (self.best_bid()?.0.0, self.best_ask()?.0.0);
        Some(spread_bps(a - b, a + b))
    }

    /// True if best bid ≥ best ask. A correctly synced Binance book should never be
    /// crossed after applying a complete event.
    pub fn is_crossed(&self) -> bool {
        match (self.best_bid(), self.best_ask()) {
            (Some((b, _)), Some((a, _))) => b >= a,
            _ => false,
        }
    }

    pub fn depth(&self, side: Side) -> usize {
        match side {
            Side::Bid => self.bids.len(),
            Side::Ask => self.asks.len(),
        }
    }

    /// Bids from best to worst.
    pub fn bids(&self) -> impl Iterator<Item = Level> + '_ {
        self.bids.iter().rev().map(|(p, q)| (*p, *q))
    }

    /// Asks from best to worst.
    pub fn asks(&self) -> impl Iterator<Item = Level> + '_ {
        self.asks.iter().map(|(p, q)| (*p, *q))
    }
}

/// `10000 * spread / mid`, from the exact integers `spread = a - b` and `mid_x2 = a + b`.
pub fn spread_bps(spread: i64, mid_x2: i64) -> f64 {
    2e4 * spread as f64 / mid_x2 as f64
}

fn set_levels(side: &mut BTreeMap<Px, Qty>, levels: &[Level]) {
    for &(px, qty) in levels {
        if qty.is_zero() {
            side.remove(&px);
        } else {
            side.insert(px, qty);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn px(s: &str) -> Px {
        Px::parse(s).unwrap()
    }
    pub fn q(s: &str) -> Qty {
        Qty::parse(s).unwrap()
    }
    pub fn lv(p: &str, qty: &str) -> Level {
        (px(p), q(qty))
    }
    pub fn upd(first: u64, last: u64, bids: Vec<Level>, asks: Vec<Level>) -> DepthUpdate {
        DepthUpdate {
            symbol: "BTCUSDT".into(),
            event_time: 0,
            first_id: first,
            last_id: last,
            bids,
            asks,
        }
    }
    pub fn snap(id: u64) -> Snapshot {
        Snapshot {
            last_update_id: id,
            bids: vec![lv("100.00", "1"), lv("99.99", "2"), lv("99.98", "3")],
            asks: vec![lv("100.01", "1"), lv("100.02", "2"), lv("100.03", "3")],
        }
    }

    #[test]
    fn snapshot_loads_sorted() {
        let b = Book::from_snapshot(&snap(10));
        assert_eq!(b.best_bid(), Some(lv("100.00", "1")));
        assert_eq!(b.best_ask(), Some(lv("100.01", "1")));
        assert_eq!(b.bids().map(|l| l.0).collect::<Vec<_>>()[2], px("99.98"));
        assert_eq!(b.update_id(), 10);
        assert!(!b.is_crossed());
    }

    #[test]
    fn spread_in_bps_of_mid() {
        // 100.00 / 100.01: spread 0.01 on a mid of 100.005.
        let b = Book::from_snapshot(&snap(10));
        let want = 1e4 * 0.01 / 100.005;
        assert!((b.spread_bps().unwrap() - want).abs() < 1e-9);
        assert_eq!(Book::default().spread_bps(), None);
    }

    #[test]
    fn zero_size_removes_level() {
        let mut b = Book::from_snapshot(&snap(10));
        b.apply(&upd(11, 11, vec![lv("100.00", "0")], vec![]));
        assert_eq!(b.qty_at(Side::Bid, px("100.00")), Qty::ZERO);
        assert_eq!(b.best_bid(), Some(lv("99.99", "2")));
        assert_eq!(b.depth(Side::Bid), 2);
        assert_eq!(b.update_id(), 11);
    }

    #[test]
    fn zero_size_for_unknown_level_is_harmless() {
        let mut b = Book::from_snapshot(&snap(10));
        let before = b.clone();
        b.apply(&upd(11, 11, vec![lv("50.00", "0")], vec![]));
        assert_eq!(
            b.bids().collect::<Vec<_>>(),
            before.bids().collect::<Vec<_>>()
        );
    }

    #[test]
    fn quantities_are_absolute_not_deltas() {
        let mut b = Book::from_snapshot(&snap(10));
        b.apply(&upd(11, 11, vec![], vec![lv("100.02", "0.5")]));
        assert_eq!(b.qty_at(Side::Ask, px("100.02")), q("0.5"));
    }

    #[test]
    fn new_level_is_inserted() {
        let mut b = Book::from_snapshot(&snap(10));
        b.apply(&upd(11, 11, vec![lv("100.005", "4")], vec![]));
        assert_eq!(b.best_bid(), Some(lv("100.005", "4")));
    }
}
