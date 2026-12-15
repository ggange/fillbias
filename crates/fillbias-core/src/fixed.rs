//! Exact fixed-point prices and quantities.
//!
//! Binance sends prices and quantities as decimal strings with 8 fractional digits
//! (e.g. `"45236.67000000"`). We parse them into integers in units of 1e-8, so:
//! - book levels are keyed by an exact integer (no `f64` keys, no `0.1 + 0.2` surprises);
//! - two prices that print the same compare equal, which the fill models rely on
//!   ("did a trade print *at our price*?");
//! - accounting can reconcile exactly (cash uses `i128` notional, see `Px::notional`).
//!
//! Range: `i64::MAX / 1e8 ≈ 9.2e10`, far above any BTCUSDT price or quantity.

use std::fmt;

use thiserror::Error;

/// Number of fractional decimal digits carried. Binance spot uses 8.
pub const DECIMALS: u32 = 8;
/// `10^DECIMALS`.
pub const SCALE: i64 = 100_000_000;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum FixedError {
    #[error("empty number")]
    Empty,
    #[error("invalid character in number {0:?}")]
    InvalidChar(String),
    #[error("more than {DECIMALS} fractional digits in {0:?}")]
    TooPrecise(String),
    #[error("number out of range: {0:?}")]
    Overflow(String),
    #[error("negative value not allowed: {0:?}")]
    Negative(String),
}

/// Parse a non-negative decimal string into units of 1e-8, exactly.
///
/// Accepts `"123"`, `"123.4"`, `"0.00000001"`. Rejects signs, exponents,
/// and more than 8 fractional digits (rather than silently rounding).
pub fn parse_e8(s: &str) -> Result<i64, FixedError> {
    if s.is_empty() {
        return Err(FixedError::Empty);
    }
    if s.starts_with('-') {
        return Err(FixedError::Negative(s.to_owned()));
    }
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return Err(FixedError::Empty);
    }
    if frac_part.len() > DECIMALS as usize {
        // Binance pads to exactly 8; trailing zeros beyond that would still be exact,
        // but we never expect them, so treat them as malformed input.
        return Err(FixedError::TooPrecise(s.to_owned()));
    }
    let digits_ok = |p: &str| p.bytes().all(|b| b.is_ascii_digit());
    if !digits_ok(int_part) || !digits_ok(frac_part) {
        return Err(FixedError::InvalidChar(s.to_owned()));
    }
    let overflow = || FixedError::Overflow(s.to_owned());
    let mut v: i64 = 0;
    for b in int_part.bytes() {
        v = v
            .checked_mul(10)
            .and_then(|v| v.checked_add(i64::from(b - b'0')))
            .ok_or_else(overflow)?;
    }
    v = v.checked_mul(SCALE).ok_or_else(overflow)?;
    let mut frac: i64 = 0;
    for b in frac_part.bytes() {
        frac = frac * 10 + i64::from(b - b'0');
    }
    frac *= 10_i64.pow(DECIMALS - frac_part.len() as u32);
    v.checked_add(frac).ok_or_else(overflow)
}

fn fmt_e8(v: i64, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let sign = if v < 0 { "-" } else { "" };
    let a = v.unsigned_abs();
    let s = SCALE as u64;
    write!(f, "{sign}{}.{:08}", a / s, a % s)
}

/// Price in units of 1e-8 quote currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Px(pub i64);

/// Quantity in units of 1e-8 base currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Qty(pub i64);

impl Px {
    pub fn parse(s: &str) -> Result<Self, FixedError> {
        parse_e8(s).map(Px)
    }
    pub fn as_f64(self) -> f64 {
        self.0 as f64 / SCALE as f64
    }
    /// Exact notional `px * qty` in units of 1e-16 quote currency.
    pub fn notional(self, q: Qty) -> i128 {
        i128::from(self.0) * i128::from(q.0)
    }
}

impl Qty {
    pub const ZERO: Qty = Qty(0);
    pub fn parse(s: &str) -> Result<Self, FixedError> {
        parse_e8(s).map(Qty)
    }
    pub fn is_zero(self) -> bool {
        self.0 == 0
    }
    pub fn as_f64(self) -> f64 {
        self.0 as f64 / SCALE as f64
    }
}

impl fmt::Display for Px {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_e8(self.0, f)
    }
}

impl fmt::Display for Qty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_e8(self.0, f)
    }
}

/// Book side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    Bid,
    Ask,
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parses_binance_strings_exactly() {
        assert_eq!(parse_e8("45236.67000000"), Ok(4_523_667_000_000));
        assert_eq!(parse_e8("0.00000001"), Ok(1));
        assert_eq!(parse_e8("0.00000000"), Ok(0));
        assert_eq!(parse_e8("1"), Ok(SCALE));
        assert_eq!(parse_e8("1.5"), Ok(150_000_000));
        assert_eq!(parse_e8(".5"), Ok(50_000_000));
        assert_eq!(parse_e8("5."), Ok(500_000_000));
    }

    #[test]
    fn rejects_malformed() {
        assert_eq!(parse_e8(""), Err(FixedError::Empty));
        assert_eq!(parse_e8("."), Err(FixedError::Empty));
        assert!(matches!(parse_e8("-1"), Err(FixedError::Negative(_))));
        assert!(matches!(parse_e8("1e5"), Err(FixedError::InvalidChar(_))));
        assert!(matches!(parse_e8("1.2.3"), Err(FixedError::InvalidChar(_))));
        assert!(matches!(
            parse_e8("0.000000001"),
            Err(FixedError::TooPrecise(_))
        ));
        assert!(matches!(
            parse_e8("99999999999999999999"),
            Err(FixedError::Overflow(_))
        ));
    }

    #[test]
    fn display_is_binance_format() {
        assert_eq!(Px(4_523_667_000_000).to_string(), "45236.67000000");
        assert_eq!(Qty(1).to_string(), "0.00000001");
    }

    proptest! {
        #[test]
        fn display_parse_roundtrip(v in 0i64..i64::MAX / 2) {
            let s = Px(v).to_string();
            prop_assert_eq!(Px::parse(&s), Ok(Px(v)));
        }
    }
}
