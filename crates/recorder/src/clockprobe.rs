//! Clock-offset probe: `GET /api/v3/time` once a minute (weight 1).
//!
//! We record `t_send`, `t_recv` (local wall clock, ns) and Binance's `serverTime` (ms).
//! Offline, `offset ≈ serverTime − (t_send + t_recv)/2` with an uncertainty of
//! ±RTT/2 (path asymmetry is unknowable from one vantage point). This is what lets the
//! README report the exchange-to-receive delay honestly: as `recv − E − offset`,
//! with the RTT/2 band, not as a single number.

use std::time::Duration;

use serde_json::json;

use crate::session::Ctx;

pub async fn run(mut ctx: Ctx) {
    let url = format!("{}/api/v3/time", ctx.args.rest_base.trim_end_matches('/'));
    let every = Duration::from_secs(ctx.args.clock_probe_secs.max(10));
    let mut tick = tokio::time::interval(every);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = ctx.shutdown.changed() => return,
        }
        let (t_send_ns, _) = ctx.stamper.now();
        let res = ctx
            .http
            .get(&url)
            .timeout(Duration::from_secs(10))
            .send()
            .await;
        let res = match res {
            Ok(r) => {
                let status = r.status().as_u16();
                r.text().await.map(|b| (status, b))
            }
            Err(e) => Err(e),
        };
        let (t_recv_ns, _) = ctx.stamper.now();
        let v = match res {
            Ok((status, body)) => {
                let server_ms = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| v["serverTime"].as_i64());
                if let Some(s) = server_ms {
                    let mid_ms = (t_send_ns + t_recv_ns) as f64 / 2e6;
                    tracing::debug!(
                        offset_ms = s as f64 - mid_ms,
                        rtt_ms = (t_recv_ns - t_send_ns) as f64 / 1e6,
                        "clock probe"
                    );
                }
                json!({"type": "clock", "t_send_ns": t_send_ns, "t_recv_ns": t_recv_ns,
                       "status": status, "server_ms": server_ms})
            }
            Err(e) => json!({"type": "clock", "t_send_ns": t_send_ns, "t_recv_ns": t_recv_ns,
                             "error": e.to_string()}),
        };
        ctx.meta(0, v);
    }
}
