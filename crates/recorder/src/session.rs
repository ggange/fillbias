//! One WebSocket session at a time, reconnecting forever until shutdown.
//!
//! Binance rules this module implements (read 2026-12-15 from
//! <https://github.com/binance/binance-spot-api-docs/blob/master/web-socket-streams.md>,
//! "General WSS information" and "WebSocket Limits"):
//! - Combined streams: `/stream?streams=<a>/<b>`, events wrapped as
//!   `{"stream":..,"data":..}`; symbols lowercase in stream names.
//! - `timeUnit=MICROSECOND` in the URL makes `E`/`T` microseconds.
//! - "A single connection to stream.binance.com is only valid for 24 hours; expect to
//!   be disconnected at the 24 hour mark." → we simply reconnect and resync; the
//!   disconnect is logged as a meta record (decision 2026-12-15).
//! - "The WebSocket server will send a ping frame every 20 seconds ... When you receive
//!   a ping, you must send a pong with a copy of ping's payload as soon as possible."
//!   tungstenite queues that pong itself when it reads the Ping; we `flush()` right
//!   away so it is sent now rather than with the next outgoing message (we send none).
//! - `serverShutdown` "will be sent when the server is about to shutdown ... establish
//!   a new connection as soon as possible" → we reconnect immediately.
//! - "300 connections per attempt every 5 minutes per IP" → exponential backoff
//!   (1 s .. 60 s, jittered) after short-lived connections keeps us far below it.
//! - "5 incoming messages per second" counts our pongs: one pong per 20 s ping is fine.
//!
//! Every frame is stamped and handed to the writer *before* anything else looks at it,
//! so the capture is complete even if parsing or the book check has a bug.
//!
//! The live book (`fillbias_core::sync::BookSync`, one per symbol) is a *monitor*: it
//! tells us, and the capture, when the stream is intact. Replay re-runs the same
//! state machine over the raw capture, so it never depends on the recorder's book.
//! On a gap (update rule (b)) the doc says "restart the process from the beginning",
//! which includes step 1 (open a connection), so we reconnect.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fillbias_core::binance::{StreamMsg, parse_snapshot, parse_stream_msg};
use fillbias_core::capture::Kind;
use fillbias_core::sync::{BookSync, SyncStep};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message;

use crate::config::RecordArgs;
use crate::snapshot::{self, SnapshotBody};
use crate::stamp::Stamper;
use crate::writer::{Pending, WriterStats};

/// Pings arrive every 20 s; three missed pings means the connection is dead.
const WATCHDOG: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// A connection that lived this long counts as healthy and resets the backoff.
const HEALTHY_AFTER: Duration = Duration::from_secs(300);
const STATS_EVERY: Duration = Duration::from_secs(60);
/// Step 4 "go back to step 3": wait a moment so the next snapshot is newer.
const REFETCH_DELAY: Duration = Duration::from_secs(1);

/// Debug-only gap injection fires at most once per run.
static GAP_INJECTED: AtomicBool = AtomicBool::new(false);

/// Shared, cheaply clonable handles every task needs.
#[derive(Clone)]
pub struct Ctx {
    pub args: Arc<RecordArgs>,
    pub tx: Sender<Pending>,
    pub stamper: Arc<Stamper>,
    pub http: reqwest::Client,
    pub shutdown: watch::Receiver<bool>,
    pub wstats: Arc<WriterStats>,
}

impl Ctx {
    /// Stamp now and queue a record. A send error means the writer is gone, which only
    /// happens during shutdown; nothing useful can be done with the record then.
    pub fn record(&self, conn: u32, kind: Kind, payload: String) {
        let (recv_ns, mono_ns) = self.stamper.now();
        self.record_at(recv_ns, mono_ns, conn, kind, payload);
    }

    pub fn record_at(&self, recv_ns: i64, mono_ns: u64, conn: u32, kind: Kind, payload: String) {
        self.wstats.queued.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(Pending {
            recv_ns,
            mono_ns,
            conn,
            kind,
            payload,
        });
    }

    pub fn meta(&self, conn: u32, v: serde_json::Value) {
        self.record(conn, Kind::Meta, v.to_string());
    }

    pub fn is_shutdown(&self) -> bool {
        *self.shutdown.borrow()
    }
}

pub fn stream_url(args: &RecordArgs) -> String {
    let speed = match args.depth_speed.as_str() {
        "1000ms" => String::new(),
        s => format!("@{s}"),
    };
    let streams: Vec<String> = args
        .symbols
        .iter()
        .flat_map(|s| {
            let s = s.to_lowercase();
            [format!("{s}@depth{speed}"), format!("{s}@trade")]
        })
        .collect();
    format!(
        "{}/stream?streams={}&timeUnit=MICROSECOND",
        args.ws_base.trim_end_matches('/'),
        streams.join("/")
    )
}

/// Backoff before reconnect attempt number `failures` (0 = reconnect immediately).
fn backoff(failures: u32, jitter_seed: u64) -> Duration {
    if failures == 0 {
        return Duration::ZERO;
    }
    let base_ms = 1000u64
        .saturating_mul(1 << (failures - 1).min(6))
        .min(60_000);
    // Jitter in [0.5, 1.0) from the clock's low bits: avoids lockstep retries without
    // pulling in a RNG dependency. Not cryptographic, doesn't need to be.
    let frac = 0.5 + (jitter_seed % 1000) as f64 / 2000.0;
    Duration::from_millis((base_ms as f64 * frac) as u64)
}

pub async fn run(mut ctx: Ctx) {
    let mut conn: u32 = 0;
    let mut failures: u32 = 0;
    while !ctx.is_shutdown() {
        conn += 1;
        let started = Instant::now();
        let reason = match connect_and_stream(&ctx, conn).await {
            Ok(r) => r,
            Err(e) => format!("error: {e:#}"),
        };
        let lived = started.elapsed();
        ctx.meta(
            conn,
            json!({"type": "disconnect", "reason": reason, "lived_s": lived.as_secs_f64()}),
        );
        if ctx.is_shutdown() {
            break;
        }
        failures = if lived >= HEALTHY_AFTER {
            0
        } else {
            failures + 1
        };
        let delay = backoff(failures, ctx.stamper.now().0 as u64);
        tracing::warn!(conn, %reason, lived_s = lived.as_secs(), delay_ms = delay.as_millis() as u64, "disconnected; reconnecting");
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = ctx.shutdown.changed() => break,
        }
    }
}

#[derive(Default)]
struct Counters {
    frames: u64,
    depth: u64,
    trades: u64,
    other: u64,
    parse_errors: u64,
    stale: u64,
    trade_id_jumps: u64,
    /// recv_us − E_us samples for this stats window.
    delay_us: Vec<i64>,
}

/// Run one connection until it ends. Returns the reason it ended.
async fn connect_and_stream(ctx: &Ctx, conn: u32) -> Result<String> {
    let url = stream_url(&ctx.args);
    ctx.meta(conn, json!({"type": "connect", "url": url}));
    let (mut ws, resp) =
        tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(&url))
            .await
            .context("connect timeout")?
            .context("connect")?;
    ctx.meta(
        conn,
        json!({"type": "connected", "http_status": resp.status().as_u16()}),
    );
    tracing::info!(conn, %url, "connected");

    // Snapshot fetches run as tasks owned by this connection: dropping the JoinSet
    // when the connection ends aborts any that are still retrying.
    let mut fetches = JoinSet::new();
    let (snap_tx, mut snap_rx) = mpsc::unbounded_channel::<SnapshotBody>();
    let mut books: HashMap<String, BookSync> = HashMap::new();
    let mut crossed: HashMap<String, bool> = HashMap::new();
    let connected_at = Instant::now();
    let mut last_trade_id: HashMap<String, u64> = HashMap::new();
    let mut c = Counters::default();
    let mut stats_at = Instant::now();
    let mut shutdown = ctx.shutdown.clone();

    enum Ev {
        Shutdown,
        Frame(Option<Result<Message, tokio_tungstenite::tungstenite::Error>>),
        Snapshot(SnapshotBody),
        Silent,
    }

    loop {
        let ev = tokio::select! {
            _ = shutdown.changed() => Ev::Shutdown,
            r = tokio::time::timeout(WATCHDOG, ws.next()) => match r {
                Ok(f) => Ev::Frame(f),
                Err(_) => Ev::Silent,
            },
            Some(s) = snap_rx.recv() => Ev::Snapshot(s),
        };
        match ev {
            Ev::Shutdown => {
                let _ = tokio::time::timeout(Duration::from_secs(2), ws.close(None)).await;
                return Ok("shutdown".into());
            }
            Ev::Silent => return Ok(format!("watchdog: no frame for {}s", WATCHDOG.as_secs())),
            Ev::Snapshot(s) => {
                // Written at the point the live sync consumes it (see capture docs).
                ctx.record(conn, Kind::Snapshot, format!("{} {}", s.symbol, s.body));
                let sync = books.entry(s.symbol.clone()).or_default();
                let step = match parse_snapshot(&s.body) {
                    Ok(snap) => sync.on_snapshot(&snap),
                    Err(e) => {
                        ctx.meta(conn, json!({"type": "snapshot_unparseable", "symbol": s.symbol, "error": e.to_string()}));
                        fetches.spawn(snapshot::fetch(
                            ctx.clone(),
                            conn,
                            s.symbol.clone(),
                            REFETCH_DELAY,
                            snap_tx.clone(),
                        ));
                        continue;
                    }
                };
                match step {
                    SyncStep::Synced { discarded, applied } => {
                        let id = sync.book().map(|b| b.update_id());
                        ctx.meta(
                            conn,
                            json!({"type": "sync_ok", "symbol": s.symbol, "update_id": id,
                                              "discarded": discarded, "applied": applied}),
                        );
                        tracing::info!(conn, symbol = %s.symbol, discarded, applied, "book synced");
                    }
                    SyncStep::SnapshotTooOld {
                        last_update_id,
                        first_u,
                    } => {
                        ctx.meta(conn, json!({"type": "snapshot_too_old", "symbol": s.symbol,
                                              "last_update_id": last_update_id, "first_u": first_u}));
                        tracing::warn!(conn, symbol = %s.symbol, "snapshot older than first event; refetching (step 4)");
                        fetches.spawn(snapshot::fetch(
                            ctx.clone(),
                            conn,
                            s.symbol.clone(),
                            REFETCH_DELAY,
                            snap_tx.clone(),
                        ));
                    }
                    SyncStep::Gap { local_id, first_id } => {
                        ctx.meta(
                            conn,
                            json!({"type": "gap", "symbol": s.symbol, "at": "sync",
                                              "local_id": local_id, "first_id": first_id}),
                        );
                        return Ok(format!("gap during sync for {}", s.symbol));
                    }
                    other => {
                        ctx.meta(conn, json!({"type": "sync_note", "symbol": s.symbol, "step": format!("{other:?}")}));
                    }
                }
            }
            Ev::Frame(None) => return Ok("stream ended".into()),
            Ev::Frame(Some(Err(e))) => return Err(e).context("websocket read"),
            Ev::Frame(Some(Ok(msg))) => {
                let (recv_ns, mono_ns) = ctx.stamper.now();
                match msg {
                    Message::Text(t) => {
                        let text = t.as_str();
                        if let Some(after) = ctx.args.inject_gap_after_secs
                            && connected_at.elapsed() >= Duration::from_secs(after)
                            && text.contains("@depth")
                            && !GAP_INJECTED.swap(true, Ordering::Relaxed)
                        {
                            // Debug: drop this depth frame from both the capture and the
                            // book, exactly as a lost message would look.
                            ctx.meta(conn, json!({"type": "injected_drop"}));
                            tracing::warn!(conn, "debug: dropped one depth frame");
                            continue;
                        }
                        ctx.record_at(recv_ns, mono_ns, conn, Kind::Ws, text.to_owned());
                        c.frames += 1;
                        match parse_stream_msg(text) {
                            Ok(StreamMsg::Depth(d)) => {
                                c.depth += 1;
                                c.delay_us.push(recv_ns / 1000 - d.event_time);
                                let symbol = d.symbol.clone();
                                let sync = books.entry(symbol.clone()).or_default();
                                match sync.on_depth(d) {
                                    SyncStep::NeedSnapshot { first_u } => {
                                        // Step 2 done: first event buffered. Step 3: fetch.
                                        ctx.meta(conn, json!({"type": "buffering", "symbol": symbol, "first_u": first_u}));
                                        fetches.spawn(snapshot::fetch(
                                            ctx.clone(),
                                            conn,
                                            symbol,
                                            Duration::ZERO,
                                            snap_tx.clone(),
                                        ));
                                    }
                                    SyncStep::Gap { local_id, first_id } => {
                                        ctx.meta(conn, json!({"type": "gap", "symbol": symbol, "at": "live",
                                                              "local_id": local_id, "first_id": first_id}));
                                        tracing::error!(conn, %symbol, local_id, first_id, "missed depth events; reconnecting");
                                        return Ok(format!("gap in {symbol}"));
                                    }
                                    SyncStep::Stale => c.stale += 1,
                                    SyncStep::Applied => {
                                        let now = sync.book().is_some_and(|b| b.is_crossed());
                                        let was =
                                            crossed.insert(symbol.clone(), now).unwrap_or(false);
                                        if now != was {
                                            let b = sync.book().expect("live");
                                            ctx.meta(conn, json!({"type": if now {"crossed"} else {"uncrossed"},
                                                "symbol": symbol, "update_id": b.update_id(),
                                                "bid": b.best_bid().map(|l| l.0.to_string()),
                                                "ask": b.best_ask().map(|l| l.0.to_string())}));
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            Ok(StreamMsg::Trade(tr)) => {
                                c.trades += 1;
                                // Heuristic only: the docs don't promise consecutive IDs.
                                if let Some(prev) = last_trade_id.insert(tr.symbol.clone(), tr.id)
                                    && tr.id != prev + 1
                                {
                                    c.trade_id_jumps += 1;
                                }
                            }
                            Ok(StreamMsg::ServerShutdown {
                                event_time,
                                shutdown_time,
                            }) => {
                                ctx.meta(conn, json!({"type": "server_shutdown", "E": event_time, "T": shutdown_time}));
                                return Ok("serverShutdown".into());
                            }
                            Ok(StreamMsg::Other) => c.other += 1,
                            Err(e) => {
                                c.parse_errors += 1;
                                tracing::warn!(conn, error = %e, "unparseable frame (kept verbatim)");
                            }
                        }
                    }
                    Message::Ping(_) => {
                        // tungstenite has queued the pong; push it out now.
                        ws.flush().await.context("flush pong")?;
                    }
                    Message::Close(frame) => {
                        let why = frame
                            .map(|f| format!("{} {}", f.code, f.reason))
                            .unwrap_or_default();
                        return Ok(format!("server close: {why}"));
                    }
                    Message::Binary(b) => {
                        ctx.meta(conn, json!({"type": "unexpected_binary", "len": b.len()}));
                    }
                    Message::Pong(_) | Message::Frame(_) => {}
                }
            }
        }
        if stats_at.elapsed() >= STATS_EVERY {
            log_stats(conn, &mut c, stats_at.elapsed(), ctx.wstats.backlog());
            stats_at = Instant::now();
        }
    }
}

fn log_stats(conn: u32, c: &mut Counters, window: Duration, writer_backlog: u64) {
    c.delay_us.sort_unstable();
    let q = |p: f64| -> f64 {
        if c.delay_us.is_empty() {
            return f64::NAN;
        }
        let i = ((c.delay_us.len() - 1) as f64 * p).round() as usize;
        c.delay_us[i] as f64 / 1000.0
    };
    tracing::info!(
        conn,
        frames_per_s = format!("{:.1}", c.frames as f64 / window.as_secs_f64()),
        depth = c.depth,
        trades = c.trades,
        other = c.other,
        parse_errors = c.parse_errors,
        stale = c.stale,
        trade_id_jumps = c.trade_id_jumps,
        recv_minus_e_ms_p50 = format!("{:.0}", q(0.5)),
        recv_minus_e_ms_p95 = format!("{:.0}", q(0.95)),
        writer_backlog,
        "stats (recv−E includes clock offset)"
    );
    let jumps = c.trade_id_jumps;
    *c = Counters {
        trade_id_jumps: jumps,
        ..Counters::default()
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff(0, 999), Duration::ZERO);
        let b1 = backoff(1, 0);
        assert_eq!(b1, Duration::from_millis(500));
        assert!(backoff(3, 999) < Duration::from_millis(4000));
        assert!(backoff(30, 999) <= Duration::from_secs(60));
    }
}
