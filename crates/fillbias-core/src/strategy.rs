//! The probe quoting strategy. It is not meant to make money; it exists to expose how
//! much the fill model matters.
//!
//! Rules:
//! - Quote `size` on each side at the touch (best bid / best ask), maker-only.
//! - When the touch moves, cancel and re-join at the new touch. Re-joining means the
//!   back of the queue there.
//! - Quotes are (re)evaluated only when the book updates (a depth event or a resync),
//!   never on a trade alone. A fill is booked at the trade, but re-joining waits for
//!   the book to show the post-trade state; otherwise one aggressive order sweeping the
//!   book (many trade prints, one depth update) would re-fill a stale quote once per
//!   print, an artifact found when tuning the defaults on 2026-12-15.
//! - After a full fill: if `requote_on_fill`, re-join at the next book update (back of
//!   the queue at the then-current touch); otherwise wait until the touch moves. The property test uses `false` so that every
//!   fill model sees exactly the same order lifecycle.
//! - Inventory limit per side: no bid while `position + size > limit`, no ask while
//!   `position - size < -limit`.
//! - Order latency: a placement or cancel decided at exchange time `t` takes effect at
//!   `t + latency`. In between, a resting order can still be filled. A placement that
//!   would cross the book on arrival is rejected (post-only) and counted.
//!
//! When the book is not trustworthy (gap or reconnect), all quotes are pulled at once,
//! with no latency. That is a data artifact, not a trading decision.

use std::collections::VecDeque;

use crate::accounting::Accounting;
use crate::book::Book;
use crate::fill::{FillModel, LevelChange, Order, TradeTick};
use crate::fixed::{Px, Qty, Side};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeConfig {
    pub size: Qty,
    /// Max absolute position (base units); `None` = no limit.
    pub inventory_limit: Option<Qty>,
    /// Order entry and cancel latency, µs of exchange time.
    pub latency_us: i64,
    pub requote_on_fill: bool,
    /// Maker fee in milli-bps (negative = rebate).
    pub fee_mbp: i64,
}

/// A simulated maker fill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fill {
    pub t_us: i64,
    pub order_id: u64,
    pub side: Side,
    pub px: Px,
    pub qty: Qty,
    pub fee_e16: i128,
    pub position_after: i64,
    /// Best bid + best ask at the time of the fill (exact; mid = this / 2).
    pub mid_x2: Option<i64>,
    /// Best ask − best bid at the time of the fill.
    pub book_spread: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Place { side: Side, px: Px, id: u64 },
    Cancel { side: Side, id: u64 },
}

fn idx(s: Side) -> usize {
    match s {
        Side::Bid => 0,
        Side::Ask => 1,
    }
}

const SIDES: [Side; 2] = [Side::Bid, Side::Ask];

pub fn mid_x2(book: &Book) -> Option<i64> {
    Some(book.best_bid()?.0.0 + book.best_ask()?.0.0)
}

pub fn book_spread(book: &Book) -> Option<i64> {
    Some(book.best_ask()?.0.0 - book.best_bid()?.0.0)
}

pub struct Run {
    pub name: String,
    pub cfg: ProbeConfig,
    model: Box<dyn FillModel>,
    /// Active (resting) orders per side.
    active: [Option<Order>; 2],
    /// What we have sent and not cancelled: (px, id), pending or active, not filled.
    sent: [Option<(Px, u64)>; 2],
    /// Price of the last fully filled order when not requoting on fill.
    filled_at: [Option<Px>; 2],
    pending: VecDeque<(i64, Action)>,
    next_id: u64,
    pub acct: Accounting,
    pub fills: Vec<Fill>,
    pub orders_placed: u64,
    pub post_only_rejects: u64,
}

impl Run {
    pub fn new(name: String, cfg: ProbeConfig, model: Box<dyn FillModel>) -> Self {
        Run {
            name,
            cfg,
            model,
            active: [None, None],
            sent: [None, None],
            filled_at: [None, None],
            pending: VecDeque::new(),
            next_id: 1,
            acct: Accounting::default(),
            fills: Vec::new(),
            orders_placed: 0,
            post_only_rejects: 0,
        }
    }

    pub fn model_name(&self) -> String {
        self.model.name()
    }

    /// Apply actions whose effective time is ≤ `t`, in the order they were sent.
    pub fn advance(&mut self, t: i64, book: &Book) {
        while let Some(&(at, a)) = self.pending.front() {
            if at > t {
                break;
            }
            self.pending.pop_front();
            self.apply(at, a, book);
        }
    }

    fn send(&mut self, t: i64, a: Action, book: &Book) {
        if self.cfg.latency_us == 0 {
            self.apply(t, a, book);
        } else {
            self.pending.push_back((t + self.cfg.latency_us, a));
        }
    }

    fn apply(&mut self, t: i64, a: Action, book: &Book) {
        match a {
            Action::Place { side, px, id } => {
                let crosses = match side {
                    Side::Bid => book.best_ask().is_some_and(|(ask, _)| px >= ask),
                    Side::Ask => book.best_bid().is_some_and(|(bid, _)| px <= bid),
                };
                if crosses {
                    self.post_only_rejects += 1;
                    if self.sent[idx(side)].map(|s| s.1) == Some(id) {
                        self.sent[idx(side)] = None;
                    }
                    return;
                }
                let o = Order {
                    id,
                    side,
                    px,
                    size: self.cfg.size,
                    remaining: self.cfg.size,
                    active_since: t,
                };
                self.model.on_join(&o, book.qty_at(side, px));
                self.active[idx(side)] = Some(o);
            }
            Action::Cancel { side, id } => {
                if self.active[idx(side)].as_ref().map(|o| o.id) == Some(id) {
                    self.active[idx(side)] = None;
                    self.model.on_remove(id);
                }
            }
        }
    }

    /// Compare what we have out with what we want, and send the difference.
    pub fn decide(&mut self, t: i64, book: &Book) {
        for side in SIDES {
            let i = idx(side);
            let touch = match side {
                Side::Bid => book.best_bid(),
                Side::Ask => book.best_ask(),
            }
            .map(|l| l.0);
            let pos = self.acct.position;
            let size = self.cfg.size.0;
            let allowed = match self.cfg.inventory_limit {
                None => true,
                Some(lim) => match side {
                    Side::Bid => pos + size <= lim.0,
                    Side::Ask => pos - size >= -lim.0,
                },
            };
            let desired = if allowed { touch } else { None };
            if self.filled_at[i] != desired {
                self.filled_at[i] = None; // touch moved: allowed to quote again
            }
            let current = self.sent[i];
            if current.map(|c| c.0) == desired {
                continue;
            }
            if let Some((_, id)) = current {
                self.sent[i] = None;
                self.send(t, Action::Cancel { side, id }, book);
            }
            if let Some(px) = desired
                && self.filled_at[i] != Some(px)
            {
                let id = self.next_id;
                self.next_id += 1;
                self.orders_placed += 1;
                self.sent[i] = Some((px, id));
                self.send(t, Action::Place { side, px, id }, book);
            }
        }
    }

    pub fn on_trade(&mut self, tick: &TradeTick, book: &Book) {
        let i = idx(tick.maker_side);
        let Some(order) = self.active[i].as_mut() else {
            return;
        };
        let q = self.model.on_trade(order, tick).0.min(order.remaining.0);
        if q <= 0 {
            return;
        }
        order.remaining = Qty(order.remaining.0 - q);
        let (id, side, px, done) = (order.id, order.side, order.px, order.remaining.is_zero());
        let fee = self.acct.on_fill(side, px, Qty(q), self.cfg.fee_mbp);
        self.fills.push(Fill {
            t_us: tick.t_us,
            order_id: id,
            side,
            px,
            qty: Qty(q),
            fee_e16: fee,
            position_after: self.acct.position,
            mid_x2: mid_x2(book),
            book_spread: book_spread(book),
        });
        if done {
            self.active[i] = None;
            self.model.on_remove(id);
            if self.sent[i].map(|s| s.1) == Some(id) {
                self.sent[i] = None;
            }
            if !self.cfg.requote_on_fill {
                self.filled_at[i] = Some(px);
            }
        }
        // No re-quote here: the book does not yet reflect this trade (depth arrives in
        // the next ≤100 ms batch), so re-joining now would rest at a stale touch and be
        // re-filled by every later print of the same sweep. Quotes are (re)placed on the
        // next book update; see `decide`.
    }

    pub fn on_level_changes(&mut self, t: i64, changes: &[LevelChange], book: &Book) {
        for ch in changes {
            if let Some(o) = self.active[idx(ch.side)].as_ref()
                && o.px == ch.px
            {
                self.model.on_level_change(o, ch);
            }
        }
        self.decide(t, book);
    }

    /// Book became untrustworthy: drop everything immediately.
    pub fn pull_all(&mut self) {
        for i in 0..2 {
            if let Some(o) = self.active[i].take() {
                self.model.on_remove(o.id);
            }
            self.sent[i] = None;
            self.filled_at[i] = None;
        }
        self.pending.clear();
    }

    /// Active order ids and their model queue estimate, for diagnostics/tests.
    pub fn active_orders(&self) -> impl Iterator<Item = &Order> {
        self.active.iter().flatten()
    }
}
