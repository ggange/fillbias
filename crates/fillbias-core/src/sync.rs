//! Binance's "How to manage a local order book correctly", as a pure state machine.
//!
//! Source (read 2026-12-15; the procedure was "corrected" per the 2025-11-12
//! changelog entry, so this follows the current text, not older versions):
//! - <https://developers.binance.com/docs/binance-spot-api-docs/web-socket-streams#how-to-manage-a-local-order-book-correctly>
//! - <https://github.com/binance/binance-spot-api-docs/blob/master/web-socket-streams.md>
//!
//! Setup, as quoted from the doc:
//! 1. Open a WebSocket connection.                       → caller (recorder session)
//! 2. "Buffer the events received from the stream. Note the `U` of the first event
//!    you received."                                      → [`BookSync::on_depth`] while not live
//! 3. Get a depth snapshot from `/api/v3/depth`.         → caller, on [`SyncStep::NeedSnapshot`]
//! 4. "If the `lastUpdateId` from the snapshot is strictly less than the `U` from
//!    step 2, go back to step 3."                         → [`SyncStep::SnapshotTooOld`]
//! 5. "In the buffered events, discard any event where `u` is <= `lastUpdateId` of
//!    the snapshot. The first buffered event should now have `lastUpdateId` within
//!    its `[U;u]` range."                                 → [`BookSync::on_snapshot`]
//! 6. "Set your local order book to the snapshot. Its update ID is `lastUpdateId`."
//! 7. "Apply the update procedure below to all buffered events, and then to all
//!    subsequent events received."
//!
//! Update procedure:
//! (a) "If the event last update ID (`u`) is less than the update ID of your local
//!     order book, ignore the event."
//! (b) "If the event first update ID (`U`) is greater than the update ID of your local
//!     order book + 1, you have missed some events. Discard your local order book and
//!     restart the process from the beginning."
//! (c) For each level "set the new quantity"; insert if absent; "If the quantity is
//!     zero, remove the price level from the order book."
//! (d) "Set the order book update ID to the last update ID (`u`) in the processed event."
//!
//! Interpretations (each one is a choice; see comments at the code):
//! - (a) is applied as `u <= id`, not `u < id`. This is consistent with step 5's `<=`.
//!   The only extra event it skips is one whose `u` equals the book's ID, i.e. the
//!   event already applied last; re-applying it would be a no-op anyway.
//! - Step 5's "should now have `lastUpdateId` within its `[U;u]` range" is not checked
//!   separately: after discarding `u <= lastUpdateId`, the remaining condition
//!   `U <= lastUpdateId + 1` is exactly rule (b) applied to the first event.
//! - On (b) the state machine discards the book and returns to step 2. Whether the
//!   caller also reconnects ("restart the process from the beginning" includes step 1)
//!   is the caller's decision; the recorder does reconnect.

use crate::binance::{DepthUpdate, Snapshot};
use crate::book::Book;

/// What happened as a result of feeding one input. Callers act on `NeedSnapshot`,
/// `SnapshotTooOld` and `Gap`; the rest are informational.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncStep {
    /// First event buffered (step 2): fetch a snapshot now (step 3).
    NeedSnapshot { first_u: u64 },
    /// Event buffered while waiting for the snapshot.
    Buffered,
    /// Step 4: snapshot older than the first buffered event; fetch another.
    SnapshotTooOld { last_update_id: u64, first_u: u64 },
    /// Steps 5–7 done: `discarded` buffered events were stale, `applied` were applied.
    Synced { discarded: usize, applied: usize },
    /// Live event applied.
    Applied,
    /// Rule (a): event already covered by the book; ignored.
    Stale,
    /// Rule (b): missed events. The book has been discarded; the next event restarts
    /// the procedure at step 2.
    Gap { local_id: u64, first_id: u64 },
    /// A snapshot arrived while no event was buffered (e.g. late, after a reset).
    /// Ignored; harmless.
    UnexpectedSnapshot,
}

#[derive(Debug, Clone)]
enum State {
    /// Nothing seen since start or since the last gap/reset.
    Idle,
    /// Steps 2–4: buffering, `first_u` noted.
    Buffering {
        first_u: u64,
        buf: Vec<DepthUpdate>,
    },
    Live(Book),
}

/// The local-book procedure for one symbol.
#[derive(Debug, Clone)]
pub struct BookSync {
    state: State,
}

impl Default for BookSync {
    fn default() -> Self {
        Self::new()
    }
}

impl BookSync {
    pub fn new() -> Self {
        BookSync { state: State::Idle }
    }

    /// Forget everything (e.g. the connection was replaced). Back to step 2.
    pub fn reset(&mut self) {
        self.state = State::Idle;
    }

    /// The synced book, if live.
    pub fn book(&self) -> Option<&Book> {
        match &self.state {
            State::Live(b) => Some(b),
            _ => None,
        }
    }

    pub fn is_live(&self) -> bool {
        matches!(self.state, State::Live(_))
    }

    /// Number of events waiting for a snapshot.
    pub fn buffered(&self) -> usize {
        match &self.state {
            State::Buffering { buf, .. } => buf.len(),
            _ => 0,
        }
    }

    pub fn on_depth(&mut self, ev: DepthUpdate) -> SyncStep {
        match &mut self.state {
            State::Idle => {
                // Step 2: buffer, note U of the first event.
                let first_u = ev.first_id;
                self.state = State::Buffering {
                    first_u,
                    buf: vec![ev],
                };
                SyncStep::NeedSnapshot { first_u }
            }
            State::Buffering { buf, .. } => {
                buf.push(ev);
                SyncStep::Buffered
            }
            State::Live(book) => {
                let step = apply_update(book, &ev);
                if matches!(step, SyncStep::Gap { .. }) {
                    // Rule (b): discard the local book, restart from step 2.
                    self.state = State::Idle;
                }
                step
            }
        }
    }

    pub fn on_snapshot(&mut self, snap: &Snapshot) -> SyncStep {
        let State::Buffering { first_u, buf } = &mut self.state else {
            return SyncStep::UnexpectedSnapshot;
        };
        // Step 4: strictly less than U → go back to step 3 (keep buffering).
        if snap.last_update_id < *first_u {
            return SyncStep::SnapshotTooOld {
                last_update_id: snap.last_update_id,
                first_u: *first_u,
            };
        }
        let buf = std::mem::take(buf);
        // Step 5: discard buffered events with u <= lastUpdateId.
        let before = buf.len();
        let keep: Vec<DepthUpdate> = buf
            .into_iter()
            .filter(|e| e.last_id > snap.last_update_id)
            .collect();
        let discarded = before - keep.len();
        // Step 6.
        let mut book = Book::from_snapshot(snap);
        // Step 7: update procedure on what's left. The first kept event must satisfy
        // U <= lastUpdateId + 1, which rule (b) checks.
        let mut applied = 0;
        for ev in &keep {
            match apply_update(&mut book, ev) {
                SyncStep::Applied => applied += 1,
                SyncStep::Stale => {}
                gap @ SyncStep::Gap { .. } => {
                    self.state = State::Idle;
                    return gap;
                }
                other => unreachable!("apply_update returned {other:?}"),
            }
        }
        self.state = State::Live(book);
        SyncStep::Synced { discarded, applied }
    }
}

/// The update procedure, rules (a)–(d), for a live book.
fn apply_update(book: &mut Book, ev: &DepthUpdate) -> SyncStep {
    let id = book.update_id();
    // (a), applied as `<=` (see module docs).
    if ev.last_id <= id {
        return SyncStep::Stale;
    }
    // (b)
    if ev.first_id > id + 1 {
        return SyncStep::Gap {
            local_id: id,
            first_id: ev.first_id,
        };
    }
    // (c) + (d)
    book.apply(ev);
    SyncStep::Applied
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book::tests::{lv, px, snap, upd};
    use crate::fixed::{Px, Qty, Side};
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    fn live_at(id: u64) -> BookSync {
        let mut s = BookSync::new();
        assert!(matches!(
            s.on_depth(upd(id, id, vec![], vec![])),
            SyncStep::NeedSnapshot { .. }
        ));
        assert!(matches!(s.on_snapshot(&snap(id)), SyncStep::Synced { .. }));
        assert_eq!(s.book().unwrap().update_id(), id);
        s
    }

    #[test]
    fn stale_diffs_before_the_snapshot_are_discarded() {
        let mut s = BookSync::new();
        // Events 91..=100 and 101..=105 arrive before the snapshot (id 103).
        assert_eq!(
            s.on_depth(upd(91, 100, vec![lv("100.00", "9")], vec![])),
            SyncStep::NeedSnapshot { first_u: 91 }
        );
        assert_eq!(
            s.on_depth(upd(101, 102, vec![lv("100.00", "8")], vec![])),
            SyncStep::Buffered
        );
        assert_eq!(
            s.on_depth(upd(103, 105, vec![lv("99.99", "7")], vec![])),
            SyncStep::Buffered
        );
        assert_eq!(s.buffered(), 3);
        // Snapshot at 103: the first two (u <= 103) are stale; the third straddles 103.
        assert_eq!(
            s.on_snapshot(&snap(103)),
            SyncStep::Synced {
                discarded: 2,
                applied: 1
            }
        );
        let b = s.book().unwrap();
        // Stale event's "8"/"9" must NOT have been applied over the snapshot's "1".
        assert_eq!(b.qty_at(Side::Bid, px("100.00")), Qty::parse("1").unwrap());
        assert_eq!(b.qty_at(Side::Bid, px("99.99")), Qty::parse("7").unwrap());
        assert_eq!(b.update_id(), 105);
    }

    #[test]
    fn snapshot_older_than_first_event_is_refused_then_retried() {
        let mut s = BookSync::new();
        s.on_depth(upd(200, 205, vec![], vec![]));
        assert_eq!(
            s.on_snapshot(&snap(150)),
            SyncStep::SnapshotTooOld {
                last_update_id: 150,
                first_u: 200
            }
        );
        assert!(!s.is_live());
        assert_eq!(s.buffered(), 1, "buffer kept across the retry");
        s.on_depth(upd(206, 210, vec![], vec![]));
        assert_eq!(
            s.on_snapshot(&snap(207)),
            SyncStep::Synced {
                discarded: 1,
                applied: 1
            }
        );
        assert_eq!(s.book().unwrap().update_id(), 210);
    }

    #[test]
    fn snapshot_equal_to_first_u_is_accepted() {
        // Step 4 says *strictly* less → equality is fine.
        let mut s = BookSync::new();
        s.on_depth(upd(300, 305, vec![], vec![]));
        assert_eq!(
            s.on_snapshot(&snap(300)),
            SyncStep::Synced {
                discarded: 0,
                applied: 1
            }
        );
    }

    #[test]
    fn id_gap_forces_resync() {
        let mut s = live_at(10);
        assert_eq!(s.on_depth(upd(11, 12, vec![], vec![])), SyncStep::Applied);
        // 13 is missing: next event starts at 14.
        assert_eq!(
            s.on_depth(upd(14, 15, vec![], vec![])),
            SyncStep::Gap {
                local_id: 12,
                first_id: 14
            }
        );
        assert!(s.book().is_none(), "book discarded");
        // Next event restarts the procedure at step 2.
        assert_eq!(
            s.on_depth(upd(16, 16, vec![], vec![])),
            SyncStep::NeedSnapshot { first_u: 16 }
        );
        assert!(matches!(s.on_snapshot(&snap(16)), SyncStep::Synced { .. }));
        assert!(s.is_live());
    }

    #[test]
    fn gap_between_snapshot_and_first_buffered_event() {
        // Snapshot 100, but buffered events jump from u=100 to U=105: events 101–104
        // were never received. Step 5's range check must fail via rule (b).
        let mut s = BookSync::new();
        s.on_depth(upd(95, 100, vec![], vec![]));
        s.on_depth(upd(105, 106, vec![], vec![]));
        assert_eq!(
            s.on_snapshot(&snap(100)),
            SyncStep::Gap {
                local_id: 100,
                first_id: 105
            }
        );
        assert!(!s.is_live());
    }

    #[test]
    fn stale_live_event_is_ignored() {
        let mut s = live_at(10);
        s.on_depth(upd(11, 20, vec![lv("100.00", "5")], vec![]));
        let before = s.book().unwrap().clone();
        // u < id and u == id: both ignored, book unchanged.
        assert_eq!(
            s.on_depth(upd(5, 15, vec![lv("100.00", "0")], vec![])),
            SyncStep::Stale
        );
        assert_eq!(
            s.on_depth(upd(18, 20, vec![lv("100.00", "0")], vec![])),
            SyncStep::Stale
        );
        assert_eq!(s.book().unwrap(), &before);
    }

    #[test]
    fn zero_size_removes_level_through_sync() {
        let mut s = live_at(10);
        s.on_depth(upd(11, 11, vec![], vec![lv("100.01", "0")]));
        let b = s.book().unwrap();
        assert_eq!(b.qty_at(Side::Ask, px("100.01")), Qty::ZERO);
        assert_eq!(b.best_ask().unwrap().0, px("100.02"));
    }

    #[test]
    fn hand_written_price_moves_never_cross() {
        // Bid lifts to 100.01 after the ask there is consumed; then the market drops.
        let mut s = live_at(10);
        let seq = [
            // ask 100.01 taken out and a bid joins at 100.01 in the same event
            upd(11, 13, vec![lv("100.01", "0.5")], vec![lv("100.01", "0")]),
            // new ask at 100.015
            upd(14, 14, vec![], vec![lv("100.015", "2")]),
            // sell sweep: bids 100.01 and 100.00 gone, ask comes down to 100.00
            upd(
                15,
                19,
                vec![lv("100.01", "0"), lv("100.00", "0")],
                vec![lv("100.00", "1")],
            ),
        ];
        for ev in seq {
            assert_eq!(s.on_depth(ev), SyncStep::Applied);
            assert!(!s.book().unwrap().is_crossed());
        }
        let b = s.book().unwrap();
        assert_eq!(b.best_bid().unwrap().0, px("99.99"));
        assert_eq!(b.best_ask().unwrap().0, px("100.00"));
    }

    #[test]
    fn late_snapshot_after_gap_is_ignored() {
        let mut s = live_at(10);
        s.on_depth(upd(20, 21, vec![], vec![]));
        assert!(!s.is_live());
        assert_eq!(s.on_snapshot(&snap(30)), SyncStep::UnexpectedSnapshot);
    }

    // ---- Property test: a valid diff stream reproduces an uncrossed reference book.
    //
    // We simulate the exchange's true book as it evolves through random uncrossed
    // states, emit Binance-style diffs (absolute qty, 0 = removed) between consecutive
    // states with contiguous IDs, deliver a snapshot taken at a random point while the
    // first events are buffered, and check that the synced book (i) equals the true
    // book after every event and (ii) is never crossed.

    type Side_ = BTreeMap<i64, i64>;

    fn diff(old: &Side_, new: &Side_) -> Vec<(Px, Qty)> {
        let mut out = Vec::new();
        for (p, q) in new {
            if old.get(p) != Some(q) {
                out.push((Px(*p), Qty(*q)));
            }
        }
        for p in old.keys() {
            if !new.contains_key(p) {
                out.push((Px(*p), Qty::ZERO));
            }
        }
        out
    }

    /// A random uncrossed book around a mid tick: bids at mid-k, asks at mid+1+k.
    fn arb_state() -> impl Strategy<Value = (Side_, Side_)> {
        (
            90i64..110,
            prop::collection::btree_map(0i64..8, 1i64..50, 0..6),
            prop::collection::btree_map(0i64..8, 1i64..50, 0..6),
        )
            .prop_map(|(mid, b, a)| {
                let bids = b.into_iter().map(|(k, q)| (mid - k, q)).collect();
                let asks = a.into_iter().map(|(k, q)| (mid + 1 + k, q)).collect();
                (bids, asks)
            })
    }

    proptest! {
        #[test]
        fn valid_stream_matches_truth_and_never_crosses(
            states in prop::collection::vec(arb_state(), 3..40),
            snap_pick in 0usize..1000,
            extra_buffered in 0usize..4,
            ids_per_event in 1u64..4,
        ) {
            // Event j takes the true book from state j to state j+1.
            let mut events = Vec::new();
            let mut id = 1000u64;
            let mut ids_after = vec![id]; // update id of the true book in state i
            for w in states.windows(2) {
                let first = id + 1;
                id += ids_per_event;
                events.push(DepthUpdate {
                    symbol: "X".into(), event_time: 0,
                    first_id: first, last_id: id,
                    bids: diff(&w[0].0, &w[1].0), asks: diff(&w[0].1, &w[1].1),
                });
                ids_after.push(id);
            }
            let to_snapshot = |i: usize| Snapshot {
                last_update_id: ids_after[i],
                bids: states[i].0.iter().map(|(p, q)| (Px(*p), Qty(*q))).collect(),
                asks: states[i].1.iter().map(|(p, q)| (Px(*p), Qty(*q))).collect(),
            };
            // The snapshot is taken at state k >= 1, i.e. after the first buffered
            // event began (step 4 would refuse state 0, correctly: 1000 < U = 1001).
            // Events up to `last_buf` arrive before the snapshot is delivered.
            let k = 1 + snap_pick % (events.len());
            let last_buf = (k + extra_buffered).min(events.len() - 1);
            let mut s = BookSync::new();
            for ev in &events[..=last_buf] {
                s.on_depth(ev.clone());
            }
            let r = s.on_snapshot(&to_snapshot(k));
            let expect_discard = k; // events 0..k have u <= ids_after[k]
            let expect_applied = (last_buf + 1).saturating_sub(k);
            prop_assert_eq!(r, SyncStep::Synced { discarded: expect_discard, applied: expect_applied });
            prop_assert_eq!(s.book().unwrap(), &Book::from_snapshot(&to_snapshot(last_buf.max(k - 1) + 1)));
            for (i, ev) in events.iter().enumerate().skip(last_buf + 1) {
                prop_assert_eq!(s.on_depth(ev.clone()), SyncStep::Applied);
                let b = s.book().unwrap();
                prop_assert!(!b.is_crossed());
                prop_assert_eq!(b, &Book::from_snapshot(&to_snapshot(i + 1)));
            }
        }
    }
}
