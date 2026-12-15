//! Fill models: when does a simulated resting maker order get filled?
//!
//! All three see the same inputs: our resting orders, public trades (with the side of
//! the *resting* order they executed against), and per-level depth changes. They only
//! differ in how they turn those into fills.
//!
//! For a **bid** resting at price P (asks are mirror images), a trade that executed
//! against resting *bids* at price p is:
//! - "through" our price if p < P: every bid at P, including ours, would have been
//!   consumed first (price priority), so we fill our whole remaining size;
//! - "at" our price if p == P: whether we fill depends on queue position;
//! - irrelevant if p > P (a better-priced bid was hit) or if it hit the ask side.
//!
//! | model           | at our price                      | through our price |
//! |-----------------|-----------------------------------|-------------------|
//! | `Touch`         | fill `min(trade qty, remaining)`  | fill remaining    |
//! | `Queue(alloc)`  | fill what is left after the queue ahead | fill remaining |
//! | `TradeThrough`  | nothing                           | fill remaining    |
//!
//! These definitions are chosen so that, for identical order lifecycles,
//! filled(TradeThrough) ≤ filled(Queue) ≤ filled(Touch), per order. The property
//! test in `sim` checks it.
//!
//! **Queue-aware model.** L2 data shows only total size per level, so our position is
//! inferred:
//! - On join, `ahead` = displayed size at our price (we join at the back; our own
//!   simulated order takes no queue space).
//! - A trade at our price consumes `ahead` first; any excess fills us.
//! - A depth update that shrinks our level by more than the trades seen at that level
//!   since the previous depth update implies cancels. Who cancelled is unknowable from
//!   L2, so it is a parameter ([`CancelAlloc`]): all `Ahead` of us (optimistic), all
//!   `Behind` us (pessimistic), or `Proportional` to the queue ahead/behind.
//! - `ahead` never exceeds the displayed size (if the level shrinks below our
//!   estimate, the estimate was wrong in the pessimistic direction; clamp it).

use std::collections::BTreeMap;

use crate::fixed::{Px, Qty, Side};

/// One of our simulated resting orders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Order {
    pub id: u64,
    pub side: Side,
    pub px: Px,
    pub size: Qty,
    pub remaining: Qty,
    /// Exchange time (µs) when the order became active.
    pub active_since: i64,
}

/// A public trade, from the resting side's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TradeTick {
    pub t_us: i64,
    pub px: Px,
    pub qty: Qty,
    /// Side of the resting (maker) order: `Bid` if `buyer_is_maker` (a seller hit the bid).
    pub maker_side: Side,
}

/// A depth change at one price level, with the trade volume seen at that level since
/// the previous depth update (trades are processed first: see `feed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelChange {
    pub side: Side,
    pub px: Px,
    pub old: Qty,
    pub new: Qty,
    pub traded_since: Qty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    At,
    Through,
    Irrelevant,
}

/// How a trade relates to a resting order.
pub fn relation(order: &Order, t: &TradeTick) -> Relation {
    if t.maker_side != order.side {
        return Relation::Irrelevant;
    }
    use std::cmp::Ordering::*;
    match (order.side, t.px.cmp(&order.px)) {
        (_, Equal) => Relation::At,
        (Side::Bid, Less) | (Side::Ask, Greater) => Relation::Through,
        _ => Relation::Irrelevant,
    }
}

pub trait FillModel {
    fn name(&self) -> String;
    /// Order became active; `displayed` = displayed size at its price right now.
    fn on_join(&mut self, order: &Order, displayed: Qty);
    /// Order left the book (cancelled or fully filled).
    fn on_remove(&mut self, order_id: u64);
    /// A trade; returns how much of `order` it fills (caller caps at `remaining`).
    fn on_trade(&mut self, order: &Order, trade: &TradeTick) -> Qty;
    /// Depth changed at the level where `order` rests.
    fn on_level_change(&mut self, order: &Order, ch: &LevelChange);
    /// Model's estimate of size ahead of `order` (for diagnostics), if it tracks one.
    fn queue_ahead(&self, _order_id: u64) -> Option<Qty> {
        None
    }
}

/// Optimistic upper bound: any trade at our price fills us (up to its size).
#[derive(Debug, Default)]
pub struct Touch;

impl FillModel for Touch {
    fn name(&self) -> String {
        "touch".into()
    }
    fn on_join(&mut self, _: &Order, _: Qty) {}
    fn on_remove(&mut self, _: u64) {}
    fn on_trade(&mut self, order: &Order, t: &TradeTick) -> Qty {
        match relation(order, t) {
            Relation::At => Qty(t.qty.0.min(order.remaining.0)),
            Relation::Through => order.remaining,
            Relation::Irrelevant => Qty::ZERO,
        }
    }
    fn on_level_change(&mut self, _: &Order, _: &LevelChange) {}
}

/// Pessimistic lower bound: only trades strictly through our price fill us.
#[derive(Debug, Default)]
pub struct TradeThrough;

impl FillModel for TradeThrough {
    fn name(&self) -> String {
        "through".into()
    }
    fn on_join(&mut self, _: &Order, _: Qty) {}
    fn on_remove(&mut self, _: u64) {}
    fn on_trade(&mut self, order: &Order, t: &TradeTick) -> Qty {
        match relation(order, t) {
            Relation::Through => order.remaining,
            _ => Qty::ZERO,
        }
    }
    fn on_level_change(&mut self, _: &Order, _: &LevelChange) {}
}

/// Who is assumed to have cancelled when a level shrinks by more than it traded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelAlloc {
    /// All cancels come from ahead of us (optimistic).
    Ahead,
    /// Cancels split pro rata between the queue ahead of us and behind us.
    Proportional,
    /// All cancels come from behind us (pessimistic).
    Behind,
}

impl CancelAlloc {
    pub fn as_str(self) -> &'static str {
        match self {
            CancelAlloc::Ahead => "ahead",
            CancelAlloc::Proportional => "prop",
            CancelAlloc::Behind => "behind",
        }
    }
}

#[derive(Debug)]
pub struct QueueAware {
    alloc: CancelAlloc,
    /// order id → estimated size ahead of us (1e-8 units).
    ahead: BTreeMap<u64, i64>,
}

impl QueueAware {
    pub fn new(alloc: CancelAlloc) -> Self {
        QueueAware {
            alloc,
            ahead: BTreeMap::new(),
        }
    }
}

impl FillModel for QueueAware {
    fn name(&self) -> String {
        format!("queue-{}", self.alloc.as_str())
    }

    fn on_join(&mut self, order: &Order, displayed: Qty) {
        self.ahead.insert(order.id, displayed.0);
    }

    fn on_remove(&mut self, order_id: u64) {
        self.ahead.remove(&order_id);
    }

    fn on_trade(&mut self, order: &Order, t: &TradeTick) -> Qty {
        match relation(order, t) {
            Relation::Through => {
                self.ahead.insert(order.id, 0);
                order.remaining
            }
            Relation::At => {
                let a = self.ahead.entry(order.id).or_insert(0);
                let consumed = t.qty.0.min(*a);
                *a -= consumed;
                Qty((t.qty.0 - consumed).min(order.remaining.0))
            }
            Relation::Irrelevant => Qty::ZERO,
        }
    }

    fn on_level_change(&mut self, order: &Order, ch: &LevelChange) {
        let Some(a) = self.ahead.get_mut(&order.id) else {
            return;
        };
        let decrease = ch.old.0 - ch.new.0;
        // Shrinkage not explained by trades seen at this level ⇒ cancels.
        let cancels = (decrease - ch.traded_since.0).max(0);
        if cancels > 0 {
            *a = match self.alloc {
                CancelAlloc::Ahead => *a - cancels.min(*a),
                CancelAlloc::Behind => *a,
                CancelAlloc::Proportional => {
                    // Queue at the moment of the cancels: displayed minus what traded.
                    let queue = (ch.old.0 - ch.traded_since.0).max(0);
                    if queue > 0 {
                        let cut = i128::from(cancels) * i128::from(*a) / i128::from(queue);
                        *a - cut as i64
                    } else {
                        *a
                    }
                }
            };
        }
        // Can't have more ahead of us than is displayed.
        *a = (*a).min(ch.new.0).max(0);
    }

    fn queue_ahead(&self, order_id: u64) -> Option<Qty> {
        self.ahead.get(&order_id).map(|&a| Qty(a))
    }
}

/// The model set used by replay, by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelKind {
    Touch,
    Queue(CancelAlloc),
    TradeThrough,
}

impl ModelKind {
    pub const ALL: [ModelKind; 5] = [
        ModelKind::Touch,
        ModelKind::Queue(CancelAlloc::Ahead),
        ModelKind::Queue(CancelAlloc::Proportional),
        ModelKind::Queue(CancelAlloc::Behind),
        ModelKind::TradeThrough,
    ];

    pub fn build(self) -> Box<dyn FillModel> {
        match self {
            ModelKind::Touch => Box::new(Touch),
            ModelKind::Queue(a) => Box::new(QueueAware::new(a)),
            ModelKind::TradeThrough => Box::new(TradeThrough),
        }
    }

    pub fn name(self) -> String {
        self.build().name()
    }

    pub fn parse(s: &str) -> Option<ModelKind> {
        ModelKind::ALL.into_iter().find(|m| m.name() == s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bid(px: i64, size: i64) -> Order {
        Order {
            id: 1,
            side: Side::Bid,
            px: Px(px),
            size: Qty(size),
            remaining: Qty(size),
            active_since: 0,
        }
    }
    fn hit_bid(px: i64, qty: i64) -> TradeTick {
        TradeTick {
            t_us: 0,
            px: Px(px),
            qty: Qty(qty),
            maker_side: Side::Bid,
        }
    }
    fn change(old: i64, new: i64, traded: i64) -> LevelChange {
        LevelChange {
            side: Side::Bid,
            px: Px(100),
            old: Qty(old),
            new: Qty(new),
            traded_since: Qty(traded),
        }
    }

    #[test]
    fn relations() {
        let o = bid(100, 5);
        assert_eq!(relation(&o, &hit_bid(100, 1)), Relation::At);
        assert_eq!(relation(&o, &hit_bid(99, 1)), Relation::Through);
        assert_eq!(relation(&o, &hit_bid(101, 1)), Relation::Irrelevant);
        let lifted_ask = TradeTick {
            maker_side: Side::Ask,
            ..hit_bid(99, 1)
        };
        assert_eq!(relation(&o, &lifted_ask), Relation::Irrelevant);
    }

    #[test]
    fn touch_and_through_bounds() {
        let o = bid(100, 5);
        assert_eq!(Touch.on_trade(&o, &hit_bid(100, 3)), Qty(3));
        assert_eq!(Touch.on_trade(&o, &hit_bid(100, 30)), Qty(5));
        assert_eq!(TradeThrough.on_trade(&o, &hit_bid(100, 30)), Qty::ZERO);
        assert_eq!(TradeThrough.on_trade(&o, &hit_bid(99, 1)), Qty(5));
    }

    #[test]
    fn queue_consumed_by_trades_then_fills() {
        let o = bid(100, 5);
        let mut m = QueueAware::new(CancelAlloc::Proportional);
        m.on_join(&o, Qty(10));
        assert_eq!(m.on_trade(&o, &hit_bid(100, 4)), Qty::ZERO);
        assert_eq!(m.queue_ahead(1), Some(Qty(6)));
        // 6 ahead, trade of 8: 2 reach us.
        assert_eq!(m.on_trade(&o, &hit_bid(100, 8)), Qty(2));
        assert_eq!(m.queue_ahead(1), Some(Qty(0)));
    }

    #[test]
    fn traded_volume_is_not_double_counted_as_cancels() {
        // Level 10 → 6 with 4 traded since the last update: no cancels.
        for alloc in [
            CancelAlloc::Ahead,
            CancelAlloc::Proportional,
            CancelAlloc::Behind,
        ] {
            let o = bid(100, 5);
            let mut m = QueueAware::new(alloc);
            m.on_join(&o, Qty(10));
            m.on_trade(&o, &hit_bid(100, 4)); // ahead 6
            m.on_level_change(&o, &change(10, 6, 4));
            assert_eq!(m.queue_ahead(1), Some(Qty(6)), "{alloc:?}");
        }
    }

    #[test]
    fn cancel_allocation_band() {
        // Join behind 10; then 4 cancel (level 10 → 6) with 20 behind us joining
        // afterwards is irrelevant: we only see 10 → 6.
        let run = |alloc| {
            let o = bid(100, 5);
            let mut m = QueueAware::new(alloc);
            m.on_join(&o, Qty(10));
            m.on_level_change(&o, &change(10, 6, 0));
            m.queue_ahead(1).unwrap().0
        };
        assert_eq!(run(CancelAlloc::Ahead), 6);
        assert_eq!(run(CancelAlloc::Behind), 6); // clamped: nobody behind us was displayed
        // Now with size behind us: join at 10, level grows to 30 (20 behind), then 30 → 22.
        let run2 = |alloc| {
            let o = bid(100, 5);
            let mut m = QueueAware::new(alloc);
            m.on_join(&o, Qty(10));
            m.on_level_change(&o, &change(10, 30, 0));
            m.on_level_change(&o, &change(30, 22, 0));
            m.queue_ahead(1).unwrap().0
        };
        assert_eq!(run2(CancelAlloc::Ahead), 2);
        assert_eq!(run2(CancelAlloc::Proportional), 10 - 8 * 10 / 30);
        assert_eq!(run2(CancelAlloc::Behind), 10);
    }

    /// The worked example in CONCEPTS.md §4: join the best bid at 100.00 with 0.1 BTC
    /// behind 4.0 displayed, then:
    /// 1. the level grows by 2.0;
    /// 2. an aggressive sell of 1.0 at 100.00 (and the depth update that reflects it);
    /// 3. the level shrinks by 2.0 with no trade (a cancel of 2.0);
    /// 4. an aggressive sell of 2.5 at 100.00;
    /// 5. an aggressive sell at 99.99.
    ///
    /// The model stores only `Q` (size ahead); `B` is implied as displayed − `Q`, because
    /// our own simulated order is never part of the displayed size.
    #[test]
    fn concepts_worked_example() {
        const P: i64 = 10_000_000_000; // 100.00 in 1e-8 units
        const P_BELOW: i64 = 9_999_000_000; // 99.99
        const BTC: i64 = 100_000_000;
        let size = BTC / 10; // 0.1
        let lvl = |old: i64, new: i64, traded: i64| LevelChange {
            side: Side::Bid,
            px: Px(P),
            old: Qty(old),
            new: Qty(new),
            traded_since: Qty(traded),
        };

        // Per model: step at which the order is completely filled, and (Q, B) after step 3.
        let mut first_fill = BTreeMap::new();
        let mut after_cancel = BTreeMap::new();
        for kind in ModelKind::ALL {
            let mut m = kind.build();
            let mut o = Order {
                id: 1,
                side: Side::Bid,
                px: Px(P),
                size: Qty(size),
                remaining: Qty(size),
                active_since: 0,
            };
            let mut displayed = 4 * BTC;
            let mut filled_at = None;
            let mut trade = |m: &mut Box<dyn FillModel>, o: &mut Order, px, qty, step| {
                if o.remaining.is_zero() {
                    return;
                }
                let q = m.on_trade(o, &hit_bid(px, qty)).0.min(o.remaining.0);
                o.remaining = Qty(o.remaining.0 - q);
                if o.remaining.is_zero() {
                    filled_at = Some(step);
                }
            };
            // Step 0: join behind 4.0.
            m.on_join(&o, Qty(displayed));
            if let Some(q) = m.queue_ahead(1) {
                assert_eq!(q.0, 4 * BTC, "{}: step 0 Q", m.name());
            }
            // Step 1: level grows by 2.0 (B += 2, Q unchanged).
            m.on_level_change(&o, &lvl(displayed, displayed + 2 * BTC, 0));
            displayed += 2 * BTC;
            if let Some(q) = m.queue_ahead(1) {
                assert_eq!(
                    (q.0, displayed - q.0),
                    (4 * BTC, 2 * BTC),
                    "{}: step 1",
                    m.name()
                );
            }
            // Step 2: aggressive sell 1.0 at 100.00, then the depth update showing it.
            trade(&mut m, &mut o, P, BTC, 2);
            m.on_level_change(&o, &lvl(displayed, displayed - BTC, BTC));
            displayed -= BTC;
            if let Some(q) = m.queue_ahead(1) {
                assert_eq!(
                    (q.0, displayed - q.0),
                    (3 * BTC, 2 * BTC),
                    "{}: step 2",
                    m.name()
                );
            }
            // Step 3: level shrinks by 2.0 with no trade: a cancel of 2.0.
            m.on_level_change(&o, &lvl(displayed, displayed - 2 * BTC, 0));
            displayed -= 2 * BTC;
            if let Some(q) = m.queue_ahead(1) {
                after_cancel.insert(m.name(), (q.0, displayed - q.0));
            }
            // Step 4: aggressive sell 2.5 at 100.00.
            trade(&mut m, &mut o, P, 5 * BTC / 2, 4);
            // Step 5: aggressive sell at 99.99 (size irrelevant: it is through our price).
            trade(&mut m, &mut o, P_BELOW, BTC, 5);
            first_fill.insert(m.name(), filled_at);
        }

        let tenth = BTC / 10;
        assert_eq!(after_cancel["queue-prop"], (18 * tenth, 12 * tenth)); // Q=1.8, B=1.2
        assert_eq!(after_cancel["queue-ahead"], (BTC, 2 * BTC)); // Q=1, B=2
        assert_eq!(after_cancel["queue-behind"], (3 * BTC, 0)); // Q=3, B=0
        assert_eq!(first_fill["touch"], Some(2));
        assert_eq!(first_fill["queue-ahead"], Some(4));
        assert_eq!(first_fill["queue-prop"], Some(4));
        assert_eq!(first_fill["queue-behind"], Some(5), "2.5 < Q=3 at step 4");
        assert_eq!(first_fill["through"], Some(5));
    }

    #[test]
    fn names_roundtrip() {
        for m in ModelKind::ALL {
            assert_eq!(ModelKind::parse(&m.name()), Some(m));
        }
    }
}
