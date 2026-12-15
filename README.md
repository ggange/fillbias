# fillbias

**Question:** how much does a naive fill model flatter a market-making backtest?

fillbias records Binance spot L2 data (diff depth + individual trades) verbatim,
rebuilds the order book deterministically, and replays a simple *probe* quoting
strategy under three fill models: an optimistic **touch** model, a **queue-aware**
model (with an explicit band for how cancels are allocated), and a pessimistic
**trade-through** model. The gap between them is the answer.

> Status (15 Dec 2026): recorder, book sync, replay and fill models are done; analysis
> is in progress. Results will appear below with 95% block-bootstrap
> confidence intervals.

## Results

_To come: table of fills/hour, spread captured, markouts (100 ms, 1 s, 5 s, 30 s),
adverse selection and net PnL per fill model, with block-bootstrap 95% CIs._

### Order-latency sweep (preliminary: first 1.47 live hours, 15 Dec)

The probe's placements and cancels are delayed by a fixed order latency, and the
headline replay is repeated at each value. Ratios are against the queue-aware model
with proportional cancel allocation (`queue-prop`). Brackets are 95% block-bootstrap
intervals (5 min blocks), all paired.

| order latency | touch / queue-prop filled qty | through / queue-prop filled qty | touch − queue-prop markout 1 s (bps) | queue-prop filled qty vs 0 ms | queue-prop Δ markout 1 s vs 0 ms (bps) |
|---|--:|--:|--:|--:|--:|
| 0 ms | 1.99 [1.81, 2.17] | 0.86 [0.84, 0.87] | 0.63 [0.55, 0.69] | 1 | 0 |
| 10 ms | 1.97 [1.79, 2.17] | 0.86 [0.84, 0.88] | 0.63 [0.56, 0.68] | 0.98 [0.97, 0.99] | −0.01 [−0.03, 0.01] |
| 50 ms | 1.98 [1.79, 2.20] | 0.86 [0.84, 0.88] | 0.66 [0.59, 0.72] | 0.89 [0.88, 0.90] | −0.05 [−0.08, −0.02] |
| 100 ms | 2.00 [1.80, 2.21] | 0.85 [0.83, 0.88] | 0.63 [0.57, 0.67] | 0.77 [0.75, 0.80] | 0.02 [−0.00, 0.03] |
| 150 ms | 2.04 [1.86, 2.24] | 0.86 [0.83, 0.88] | 0.64 [0.59, 0.69] | 0.69 [0.65, 0.73] | 0.05 [0.00, 0.11] |
| 250 ms | 1.98 [1.79, 2.18] | 0.87 [0.85, 0.89] | 0.64 [0.59, 0.68] | 0.61 [0.56, 0.66] | 0.07 [−0.01, 0.17] |

- The **bias does not depend on latency** in this range. Touch fills about twice what
  the queue-aware model fills, with about 0.6 bps better 1 s markouts, at every value.
- **Latency lowers fills for every model**, by roughly the same factor, so the ratios
  hold. At 250 ms the queue-aware model fills 0.61 [0.56, 0.66] of what it fills at 0 ms.
- **Markouts barely move**: the change is under 0.1 bps at every latency. In this range
  latency costs fills, not fill quality.
- The last two columns compare each latency with 0 ms on the same resampled blocks.
  This works because every set is replayed from the same frozen copy of the capture.
- The latency applies to order entry only. The probe still sees the book at the
  exchange's event time; see Limits.

These numbers will be replaced by the full-capture run.

## Layout

| Path | What |
|---|---|
| `crates/fillbias-core` | Pure library: exact fixed-point prices, Binance message parsing, L2 book, the documented book-sync procedure as a state machine, capture format |
| `crates/recorder` | Tokio binary: records streams verbatim to hourly zstd files; `capcheck` integrity report |
| `crates/replay` | Replays a capture through the probe strategy under every fill model in lockstep; writes Parquet |
| `analysis/` | Python (Polars): metrics, bootstrap CIs, charts |

## Recording

```sh
caffeinate -dimsu cargo run --release -p recorder -- record --symbols BTCUSDT --data-dir ~/fillbias-data
cargo run --release -p recorder -- capcheck ~/fillbias-data
```

```sh
scripts/run_replays.sh ~/fillbias-data results/ 0,10,50
cd analysis && uv run fillbias-report ../results --out ../report
```

The script reproduces every replay behind the results, one result set per setting and
per simulated order latency (the report compares fill models within a set).

### Probe settings (decided 2026-12-15, on the first 0.8 h of data)

| Setting | Headline | Also reported | Why |
|---|---|---|---|
| Quote size | 0.001 BTC | 0.01 BTC | small enough that "our orders take no queue space" is plausible |
| Requote after a full fill | on | off | "quote both sides continuously"; *off* isolates the queue effect |
| Inventory limit | 10x size | none | a guard; time at the limit is reported per model (first hour: ≤0.2% for touch and queue models, ~12% for trade-through, hence the no-limit row) |
| Fill metric basis | filled quantity | fill-event counts (footnote) | per order, filled quantity nests across models; event counts do not |

Quotes are placed and moved only on book updates, never on a trade alone. Otherwise
one aggressive order sweeping the book would re-fill a stale quote once per trade print.

### Analysis settings (decided 2026-12-15)

| Setting | Value | Why |
|---|---|---|
| Reference fill model | queue-aware, cancels allocated proportionally | middle of the plausible range; "ahead" and "behind" bound it |
| Markout reference price | mid | with a one-tick BTCUSDT spread, microprice differs from mid by less than a tick |
| Bootstrap block length | 5 min, re-run at 1, 15, 30 min | conclusions must not depend on it; the report shows all four |
| Headline comparison | touch vs queue-prop: filled qty per live hour (ratio) and 5 s markout (difference), paired | fixed on 2026-12-15, before the full-capture run but after seeing the first hour; 1 s and 30 s markouts are also shown |
| Maker fee | 0, 7.5, 10 bps | gross; VIP 0 with the BNB discount; VIP 0 standard ([fee schedule](https://www.binance.com/en/fee/schedule), read 2026-12-15) |

Fees scale with filled notional, so they do not cancel between models: a model that
fills twice the quantity pays twice the fees. At 10 bps they exceed the measured
markouts by an order of magnitude.

Each capture line is `recv_ns  mono_ns  seq  conn  kind  payload`. The payload is the
WebSocket frame (`W`) or REST snapshot (`S`) exactly as Binance sent it, or a
recorder meta event (`M`): connects, disconnects, gaps, resyncs, clock probes.
The recorder keeps a local book only to check the stream is intact. Replay re-derives
everything from the raw bytes.

The book-sync rules follow Binance's *How to manage a local order book correctly*,
read on 2026-12-15. The rules are quoted in
[`crates/fillbias-core/src/sync.rs`](crates/fillbias-core/src/sync.rs) together with the
two interpretations we made.

### Recorder checks (run 2026-12-15)

| Check | Result |
|---|---|
| Connection survives the 60 s pong deadline (Binance pings every 20 s) | 95 s+ on one connection, no disconnect |
| Clean Ctrl-C | file decodes fully; last records `disconnect` → `shutdown{clean:true}` |
| `kill -9` | file readable up to 0.99 s before the kill; no `seq` breaks |
| Injected dropped depth frame | `gap` → reconnect after 0.5 s → `sync_ok`; replayed sync finds the same gap; 2.6 s unsynced |
| Snapshot vs first buffered event (step 4) on live data | satisfied; unit- and property-tested for the failure case |

## Limits

This is a measurement exercise, not a trading system. Specifically:

- **L2, not L3.** Binance's public feed gives aggregated size per price level. It does
  not give individual orders (buyer and seller order IDs were removed from the trade
  stream in 2024). Our queue position is *inferred*, and how cancels are attributed
  ahead of or behind us is an assumption. We report it as a band, not a point.
- **Depth updates are batched** (100 ms). Several changes at a level arrive as one net
  change, and trades and depth come on separate streams with different delays. Whether a
  size decrease was a trade or a cancel is therefore partly a modelling choice.
- **Simulated orders take no queue space and have no market impact.** Nobody reacts to
  our quotes, and our size never sits in the book other participants see.
- **Not low latency; delays include clock offset.** Data is received in Brussels over
  the public internet, on a laptop. The local clock is NTP-synced. A clock probe against Binance's server time gives the
  offset only to within ±RTT/2 (about ±120–160 ms), so the exchange-to-receive delay is
  reported as a band. Measured on the first 1.47 live hours (15 Dec, `capcheck`), with
  receive time minus Binance's event time `E`:

  | | p5 | p50 | p95 | p99 |
  |---|--:|--:|--:|--:|
  | depth updates (ms) | 123 | 126 | 1476 | 5519 |
  | trades (ms) | 124 | 265 | 2396 | 6939 |
  | clock-probe round trip (ms) | 234 | 240 | 671 | 889 |

  The lowest-RTT probe gives a clock offset of 5 ± 116 ms, so the median depth delay is
  about 130 ms, known only to ±116 ms. Trades arrive later than depth updates; we have not
  established why. Full-capture values will replace these.
- **Feed delay is not simulated.** Replay runs on the exchange's event time, so the probe
  reacts to a book update the moment Binance stamps it. Our measured receive delay
  (about 125 ms median for depth, larger for trades, plus the clock band above) is not
  added. The order-latency sweep covers order entry only.
- **One venue, one symbol, roughly one day** of data. Conclusions may not transfer to
  other regimes, venues or instruments.
- **The strategy is a probe, not an edge.** It exists to expose fill-model bias. Its PnL
  is not evidence of anything tradable.
