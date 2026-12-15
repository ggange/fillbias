//! REST depth snapshot fetch (`GET /api/v3/depth`), step 3 of Binance's local order
//! book procedure.
//!
//! Rules implemented (read 2026-12-15):
//! - <https://developers.binance.com/docs/binance-spot-api-docs/rest-api/market-data-endpoints>:
//!   `limit` max 7500; weight 250 for 1001–5000 (our default 5000, matching the
//!   doc's example in "How to manage a local order book correctly").
//! - <https://developers.binance.com/docs/binance-spot-api-docs/rest-api/general-api-information>:
//!   "HTTP 429 return code is used when breaking a request rate limit"; "HTTP 418 ...
//!   when an IP has been auto-banned for continuing to send requests after receiving
//!   429 codes"; "A Retry-After header is sent with a 418 or 429 responses and will give
//!   the number of seconds required to wait". We always honour it.
//! - The live `exchangeInfo` reports REQUEST_WEIGHT 6000/minute; we use a few hundred
//!   per resync, so we never approach it unless something loops, which the minimum
//!   retry delay below prevents.
//!
//! Every attempt is logged as a meta record with send/receive times and status, so
//! the capture shows exactly how each snapshot was obtained.

use std::time::Duration;

use serde_json::json;
use tokio::sync::mpsc::UnboundedSender;

use crate::session::Ctx;

const MIN_RETRY: Duration = Duration::from_secs(2);
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub struct SnapshotBody {
    pub symbol: String,
    pub body: String,
}

pub async fn fetch(
    ctx: Ctx,
    conn: u32,
    symbol: String,
    delay: Duration,
    out: UnboundedSender<SnapshotBody>,
) {
    tokio::time::sleep(delay).await;
    let url = format!(
        "{}/api/v3/depth?symbol={}&limit={}",
        ctx.args.rest_base.trim_end_matches('/'),
        symbol,
        ctx.args.snapshot_limit
    );
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        let (t_send_ns, _) = ctx.stamper.now();
        let res = ctx.http.get(&url).timeout(REQUEST_TIMEOUT).send().await;
        let wait = match res {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let header = |name: &str| {
                    resp.headers()
                        .get(name)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned)
                };
                let retry_after = header("retry-after");
                let used_weight = header("x-mbx-used-weight-1m");
                let body = resp.text().await;
                let (t_recv_ns, _) = ctx.stamper.now();
                ctx.meta(
                    conn,
                    json!({
                        "type": "snapshot_response", "symbol": symbol, "attempt": attempt,
                        "status": status, "t_send_ns": t_send_ns, "t_recv_ns": t_recv_ns,
                        "used_weight_1m": used_weight, "retry_after": retry_after,
                        "body_error": body.as_ref().err().map(|e| e.to_string()),
                    }),
                );
                match (status, body) {
                    (200, Ok(body)) => {
                        let _ = out.send(SnapshotBody { symbol, body });
                        return;
                    }
                    (429 | 418, _) => {
                        let w = retry_after
                            .and_then(|s| s.parse::<u64>().ok())
                            .map(Duration::from_secs)
                            .unwrap_or(DEFAULT_RETRY_AFTER);
                        tracing::error!(
                            status,
                            wait_s = w.as_secs(),
                            "rate limited by Binance; backing off"
                        );
                        w.max(MIN_RETRY)
                    }
                    (s, _) => {
                        tracing::warn!(status = s, attempt, "snapshot request failed");
                        MIN_RETRY
                    }
                }
            }
            Err(e) => {
                ctx.meta(
                    conn,
                    json!({"type": "snapshot_error", "symbol": symbol, "attempt": attempt,
                           "t_send_ns": t_send_ns, "error": e.to_string()}),
                );
                tracing::warn!(error = %e, attempt, "snapshot request error");
                MIN_RETRY
            }
        };
        tokio::time::sleep(wait).await;
    }
}
