//! Exact cash/inventory accounting for simulated maker fills.
//!
//! Units:
//! - position: base quantity in 1e-8 units (`Qty` scale), signed (+ long);
//! - cash and fees: quote currency in 1e-16 units (price e8 × qty e8), `i128`, so
//!   summing a day of fills is exact and the reconciliation test can demand equality;
//! - fee rate: milli-basis-points (1 bp = 1000 mbp), integer, so a fee is
//!   `notional × mbp / 10_000_000`, truncated toward zero. A negative rate is a rebate.
//!
//! Sign convention: buying spends cash, selling receives it; fees are always paid out
//! of cash (a rebate makes the fee negative, adding cash).

use crate::fixed::{Px, Qty, Side};

/// Fee divisor: 1 mbp = 1e-7 of notional.
const MBP_DIVISOR: i128 = 10_000_000;

/// Fee in 1e-16 quote units for a fill of `px × qty` at `fee_mbp` milli-bps.
pub fn fee_e16(px: Px, qty: Qty, fee_mbp: i64) -> i128 {
    px.notional(qty) * i128::from(fee_mbp) / MBP_DIVISOR
}

/// Convert a fee in bps (e.g. from the CLI) to integer milli-bps, rounding to nearest.
pub fn bps_to_mbp(bps: f64) -> i64 {
    (bps * 1000.0).round() as i64
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Accounting {
    /// Signed base position, 1e-8 units.
    pub position: i64,
    /// Cash including fees, 1e-16 quote units.
    pub cash_e16: i128,
    /// Total fees paid (negative = net rebate), 1e-16 quote units.
    pub fees_e16: i128,
    pub n_fills: u64,
    /// Total traded base quantity, 1e-8 units.
    pub volume: i64,
}

impl Accounting {
    /// Book one fill; returns the fee charged (1e-16 quote units).
    pub fn on_fill(&mut self, side: Side, px: Px, qty: Qty, fee_mbp: i64) -> i128 {
        let notional = px.notional(qty);
        let fee = fee_e16(px, qty, fee_mbp);
        match side {
            // Our bid filled: we bought.
            Side::Bid => {
                self.position += qty.0;
                self.cash_e16 -= notional;
            }
            Side::Ask => {
                self.position -= qty.0;
                self.cash_e16 += notional;
            }
        }
        self.cash_e16 -= fee;
        self.fees_e16 += fee;
        self.n_fills += 1;
        self.volume += qty.0;
        fee
    }

    /// Mark-to-market value (cash + position × mark), 1e-16 quote units.
    pub fn mtm_e16(&self, mark: Px) -> i128 {
        self.cash_e16 + i128::from(self.position) * i128::from(mark.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn round_trip_at_same_price_costs_two_fees() {
        let mut a = Accounting::default();
        let px = Px::parse("50000").unwrap();
        let q = Qty::parse("0.001").unwrap();
        a.on_fill(Side::Bid, px, q, 1000); // 1 bp
        a.on_fill(Side::Ask, px, q, 1000);
        assert_eq!(a.position, 0);
        // 2 × 1 bp × 50 USDT = 0.01 USDT = 1e14 in 1e-16 units.
        assert_eq!(a.fees_e16, 100_000_000_000_000);
        assert_eq!(a.cash_e16, -a.fees_e16);
    }

    #[test]
    fn rebate_adds_cash() {
        let mut a = Accounting::default();
        a.on_fill(
            Side::Ask,
            Px::parse("100").unwrap(),
            Qty::parse("1").unwrap(),
            -500,
        );
        assert!(a.fees_e16 < 0);
        assert!(a.cash_e16 > Px::parse("100").unwrap().notional(Qty::parse("1").unwrap()));
    }

    #[test]
    fn bps_conversion() {
        assert_eq!(bps_to_mbp(1.0), 1000);
        assert_eq!(bps_to_mbp(-0.5), -500);
        assert_eq!(bps_to_mbp(7.5), 7500);
    }

    proptest! {
        /// Cash and inventory reconcile with the fill list, computed independently.
        #[test]
        fn reconciles_with_fill_list(
            fills in prop::collection::vec((any::<bool>(), 1i64..10_000_000_000_000, 1i64..100_000_000), 0..200),
            fee_mbp in -2000i64..12_000,
        ) {
            let mut a = Accounting::default();
            for &(buy, p, q) in &fills {
                let side = if buy { Side::Bid } else { Side::Ask };
                a.on_fill(side, Px(p), Qty(q), fee_mbp);
            }
            let pos: i64 = fills.iter().map(|&(b, _, q)| if b { q } else { -q }).sum();
            let gross: i128 = fills.iter().map(|&(b, p, q)| {
                let n = i128::from(p) * i128::from(q);
                if b { -n } else { n }
            }).sum();
            let fees: i128 = fills.iter().map(|&(_, p, q)| i128::from(p) * i128::from(q) * i128::from(fee_mbp) / 10_000_000).sum();
            prop_assert_eq!(a.position, pos);
            prop_assert_eq!(a.fees_e16, fees);
            prop_assert_eq!(a.cash_e16, gross - fees);
            prop_assert_eq!(a.n_fills, fills.len() as u64);
        }
    }
}
