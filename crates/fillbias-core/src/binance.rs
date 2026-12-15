//! Minimal typed parsing of Binance spot market-data messages.
//!
//! The capture stores every frame verbatim; this module is how the recorder (live
//! book check) and replay turn those bytes into typed values. Only fields we use are
//! parsed; unknown fields are ignored so additive changes on Binance's side don't
//! break us.
//!
//! Payload shapes (read 2026-12-15):
//! <https://github.com/binance/binance-spot-api-docs/blob/master/web-socket-streams.md>
//! - Combined stream wrapper: `{"stream":"<streamName>","data":<rawPayload>}`
//! - Diff depth: `{"e":"depthUpdate","E":..,"s":..,"U":..,"u":..,"b":[[p,q]..],"a":[[p,q]..]}`
//! - Trade: `{"e":"trade","E":..,"s":..,"t":..,"p":..,"q":..,"T":..,"m":..,"M":..}`
//! - Server shutdown: `{"e":"serverShutdown","E":..,"T":..}`
//! - REST `GET /api/v3/depth`: `{"lastUpdateId":..,"bids":[[p,q]..],"asks":[[p,q]..]}`
//!
//! Time fields (`E`, `T`) are milliseconds unless the connection URL carries
//! `timeUnit=MICROSECOND`; the recorder always requests microseconds and records the
//! URL in each file header.

use serde::Deserialize;
use thiserror::Error;

use crate::fixed::{FixedError, Px, Qty};

#[derive(Debug, Error)]
pub enum ParseError {
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("number: {0}")]
    Fixed(#[from] FixedError),
}

/// One price level as `(price, absolute quantity)`. Quantity 0 means "remove".
pub type Level = (Px, Qty);

/// A diff-depth event (`<symbol>@depth@100ms`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepthUpdate {
    pub symbol: String,
    /// `E`: exchange event time (µs when `timeUnit=MICROSECOND`).
    pub event_time: i64,
    /// `U`: first update ID in event.
    pub first_id: u64,
    /// `u`: final update ID in event.
    pub last_id: u64,
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
}

/// An individual trade (`<symbol>@trade`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trade {
    pub symbol: String,
    pub event_time: i64,
    /// `T`: trade time.
    pub trade_time: i64,
    /// `t`: trade ID.
    pub id: u64,
    pub px: Px,
    pub qty: Qty,
    /// `m`: is the buyer the market maker? `true` ⇒ the aggressor sold (hit the bid).
    pub buyer_is_maker: bool,
}

/// REST depth snapshot (`GET /api/v3/depth`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub last_update_id: u64,
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
}

/// A parsed combined-stream frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamMsg {
    Depth(DepthUpdate),
    Trade(Trade),
    /// `T` = upcoming shutdown time.
    ServerShutdown {
        event_time: i64,
        shutdown_time: i64,
    },
    /// Anything else (subscription acks, errors, streams we don't use).
    Other,
}

#[derive(Deserialize)]
struct Combined {
    data: Data,
}

#[derive(Deserialize)]
#[serde(tag = "e")]
enum Data {
    #[serde(rename = "depthUpdate")]
    Depth(DepthRaw),
    #[serde(rename = "trade")]
    Trade(TradeRaw),
    #[serde(rename = "serverShutdown")]
    ServerShutdown {
        #[serde(rename = "E")]
        event_time: i64,
        #[serde(rename = "T")]
        shutdown_time: i64,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct DepthRaw {
    #[serde(rename = "E")]
    event_time: i64,
    s: String,
    #[serde(rename = "U")]
    first_id: u64,
    u: u64,
    b: Vec<(String, String)>,
    a: Vec<(String, String)>,
}

#[derive(Deserialize)]
struct TradeRaw {
    #[serde(rename = "E")]
    event_time: i64,
    s: String,
    t: u64,
    p: String,
    q: String,
    #[serde(rename = "T")]
    trade_time: i64,
    m: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotRaw {
    last_update_id: u64,
    bids: Vec<(String, String)>,
    asks: Vec<(String, String)>,
}

fn levels(raw: Vec<(String, String)>) -> Result<Vec<Level>, FixedError> {
    raw.into_iter()
        .map(|(p, q)| Ok((Px::parse(&p)?, Qty::parse(&q)?)))
        .collect()
}

/// Parse one combined-stream text frame. Frames that are valid JSON but not a
/// combined-stream event (e.g. `{"result":null,"id":1}`) return `StreamMsg::Other`.
pub fn parse_stream_msg(text: &str) -> Result<StreamMsg, ParseError> {
    let Ok(c) = serde_json::from_str::<Combined>(text) else {
        // Not shaped like `{"stream":..,"data":{"e":..}}`: still must be JSON.
        serde_json::from_str::<serde::de::IgnoredAny>(text)?;
        return Ok(StreamMsg::Other);
    };
    Ok(match c.data {
        Data::Depth(d) => StreamMsg::Depth(DepthUpdate {
            symbol: d.s,
            event_time: d.event_time,
            first_id: d.first_id,
            last_id: d.u,
            bids: levels(d.b)?,
            asks: levels(d.a)?,
        }),
        Data::Trade(t) => StreamMsg::Trade(Trade {
            symbol: t.s,
            event_time: t.event_time,
            trade_time: t.trade_time,
            id: t.t,
            px: Px::parse(&t.p)?,
            qty: Qty::parse(&t.q)?,
            buyer_is_maker: t.m,
        }),
        Data::ServerShutdown {
            event_time,
            shutdown_time,
        } => StreamMsg::ServerShutdown {
            event_time,
            shutdown_time,
        },
        Data::Other => StreamMsg::Other,
    })
}

/// Parse a REST depth snapshot body.
pub fn parse_snapshot(body: &str) -> Result<Snapshot, ParseError> {
    let r: SnapshotRaw = serde_json::from_str(body)?;
    Ok(Snapshot {
        last_update_id: r.last_update_id,
        bids: levels(r.bids)?,
        asks: levels(r.asks)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Copied from a live capture on 2026-12-15 (trimmed levels).
    const DEPTH: &str = r#"{"stream":"btcusdt@depth@100ms","data":{"e":"depthUpdate","E":1797330264914424,"s":"BTCUSDT","U":105382032088,"u":105382032103,"b":[["45236.67000000","0.08432000"],["45235.38000000","0.00000000"]],"a":[["45236.89000000","1.32185000"]]}}"#;
    const TRADE: &str = r#"{"stream":"btcusdt@trade","data":{"e":"trade","E":1672515782136,"s":"BTCUSDT","t":12345,"p":"0.001","q":"100","T":1672515782135,"m":true,"M":true}}"#;

    #[test]
    fn parses_depth() {
        let StreamMsg::Depth(d) = parse_stream_msg(DEPTH).unwrap() else {
            panic!("not depth")
        };
        assert_eq!(d.symbol, "BTCUSDT");
        assert_eq!((d.first_id, d.last_id), (105382032088, 105382032103));
        assert_eq!(d.bids[1], (Px::parse("45235.38").unwrap(), Qty::ZERO));
        assert_eq!(d.asks.len(), 1);
    }

    #[test]
    fn parses_trade() {
        let StreamMsg::Trade(t) = parse_stream_msg(TRADE).unwrap() else {
            panic!("not trade")
        };
        assert_eq!(t.id, 12345);
        assert!(t.buyer_is_maker);
        assert_eq!(t.qty, Qty::parse("100").unwrap());
        assert_eq!(t.trade_time, 1672515782135);
    }

    #[test]
    fn parses_server_shutdown_and_other() {
        let s = r#"{"stream":"!serverShutdown","data":{"e":"serverShutdown","E":1770123456789,"T":1770124000000}}"#;
        assert_eq!(
            parse_stream_msg(s).unwrap(),
            StreamMsg::ServerShutdown {
                event_time: 1770123456789,
                shutdown_time: 1770124000000
            }
        );
        assert_eq!(
            parse_stream_msg(r#"{"result":null,"id":1}"#).unwrap(),
            StreamMsg::Other
        );
        assert!(parse_stream_msg("not json").is_err());
    }

    #[test]
    fn parses_snapshot() {
        let s = r#"{"lastUpdateId":1027024,"bids":[["4.00000000","431.00000000"]],"asks":[["4.00000200","12.00000000"]]}"#;
        let snap = parse_snapshot(s).unwrap();
        assert_eq!(snap.last_update_id, 1027024);
        assert_eq!(snap.asks[0].0, Px(400_000_200));
    }
}
