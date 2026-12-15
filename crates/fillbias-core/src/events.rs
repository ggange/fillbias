//! Typed events from raw capture records. Shared by `capcheck` (today) and replay.

use crate::binance::{
    DepthUpdate, ParseError, Snapshot, StreamMsg, Trade, parse_snapshot, parse_stream_msg,
};
use crate::capture::{Kind, Record, split_snapshot_payload};

#[derive(Debug, Clone)]
pub enum CapEvent {
    Depth(DepthUpdate),
    Trade(Trade),
    Snapshot {
        symbol: String,
        snapshot: Snapshot,
    },
    ServerShutdown,
    /// Recorder meta record (`{"type": ...}`).
    Meta(serde_json::Value),
    /// Valid frame we don't use (acks, other streams).
    Other,
}

pub fn parse_record(r: &Record) -> Result<CapEvent, ParseError> {
    Ok(match r.kind {
        Kind::Ws | Kind::Escaped => match parse_stream_msg(&r.payload)? {
            StreamMsg::Depth(d) => CapEvent::Depth(d),
            StreamMsg::Trade(t) => CapEvent::Trade(t),
            StreamMsg::ServerShutdown { .. } => CapEvent::ServerShutdown,
            StreamMsg::Other => CapEvent::Other,
        },
        Kind::Snapshot => {
            let (symbol, body) = split_snapshot_payload(&r.payload).unwrap_or(("", &r.payload));
            CapEvent::Snapshot {
                symbol: symbol.to_owned(),
                snapshot: parse_snapshot(body)?,
            }
        }
        Kind::Meta => CapEvent::Meta(serde_json::from_str(&r.payload)?),
    })
}

/// The `"type"` of a meta record, or `""`.
pub fn meta_type(v: &serde_json::Value) -> &str {
    v.get("type").and_then(|t| t.as_str()).unwrap_or("")
}
