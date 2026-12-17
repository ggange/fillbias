# fillbias

**Question:** how much does a naive fill model flatter a market-making backtest?

fillbias records Binance spot L2 data (diff depth + individual trades) verbatim,
rebuilds the order book deterministically, and replays a simple *probe* quoting
strategy under three fill models: an optimistic **touch** model, a **queue-aware**
model (with an explicit band for how cancels are allocated), and a pessimistic
**trade-through** model. The gap between them is the answer.

> Status (17 Dec 2026): done. Results below come from 44.6 live hours of BTCUSDT recorded
> 15–17 Dec 2026. The full report is [`report/results.md`](report/results.md).

## Results

**Answer.** On this data the optimistic touch model fills **1.95× [1.92, 1.99]** the
quantity of the queue-aware reference (`queue-prop`), and its fills look
**0.62 [0.60, 0.64] bps better** at a 5 s markout. Both numbers flatter the backtest. The
uncertainty about cancel allocation is much smaller than the touch bias: queue-ahead and
queue-behind fill 1.15× and 0.95× of the reference.

Probe: 0.001 BTC per side, re-quoted after a full fill, inventory limit 0.01 BTC, 0 ms
order latency, 44.57 live hours in 539 blocks of 5 min. Brackets: 95% block-bootstrap
intervals. Paired columns use the same resampled blocks for both models.

| model | filled qty / live h (quote sizes) | ratio vs queue-prop | markout 1 s (bps) | markout 30 s (bps) | Δ markout 5 s vs queue-prop (bps) | time at inventory limit |
|---|--:|--:|--:|--:|--:|--:|
| touch | 7403 [7134, 7689] | 1.95 [1.92, 1.99] | −0.50 [−0.52, −0.48] | −0.56 [−0.58, −0.53] | +0.62 [0.60, 0.64] | 0.2% |
| queue-ahead | 4367 [4190, 4545] | 1.15 [1.15, 1.16] | −0.94 [−0.96, −0.91] | −1.06 [−1.10, −1.01] | +0.13 [0.13, 0.14] | 0.1% |
| **queue-prop** (ref) | 3788 [3617, 3958] | 1 | −1.07 [−1.09, −1.05] | −1.20 [−1.26, −1.15] | 0 | 0.0% |
| queue-behind | 3597 [3428, 3767] | 0.95 [0.95, 0.95] | −1.11 [−1.13, −1.09] | −1.24 [−1.30, −1.19] | −0.04 [−0.05, −0.04] | 0.3% |
| through | 3270 [3112, 3428] | 0.86 [0.86, 0.87] | −1.22 [−1.23, −1.20] | −1.38 [−1.44, −1.32] | −0.15 [−0.16, −0.14] | 20.7% |

![Filled quantity relative to queue-prop, per result set](report/fill_ratio.png)
![Markout curve per fill model](report/markout_curve.png)

What the numbers say:

- **The optimistic model gets both more fills and better ones.** A touch fill needs only a
  trade at our price. A queue fill also needs the queue ahead of us to be used up, and that
  is the case where the level is being eaten and the price tends to go through it. So the
  fills the queue model drops are the more benign ones: adverse selection, seen through the
  fill model. Every model has negative markouts at every horizon from 0.1 s to 30 s.
- **Ordering is monotone** in how strict the model is (touch > ahead > prop > behind >
  through), both for fills and for markouts. Every interval against queue-prop excludes 0
  (ratios exclude 1).
- **Spread capture is negligible; adverse selection is everything.** BTCUSDT trades at
  a one-tick spread. Over the whole run, the queue-prop probe captures 2.22 USDT of
  spread against −932.18 USDT of mid move after its fills (gross −929.96 USDT). Touch:
  3.09 vs −837.68.
- **The bias does not translate into net profit.** At 0 fees touch loses
  2.1 [1.5, 2.7] USDT per live hour less than queue-prop. At the VIP 0 maker fee (10 bps)
  every model loses 10.6–11.4 bps of notional, and touch looks *worse* per hour
  (−158.5 [−164.1, −152.9] USDT/h vs queue-prop), because it pays fees on twice the
  quantity. The full PnL table is in the report.

### Robustness

Filled-quantity ratio against `queue-prop` in each result set (paired, 95% CI):

| set | settings | touch | queue-ahead | queue-behind | through |
|---|---|--:|--:|--:|--:|
| headline | size 0.001, requote on, limit 0.01 | 1.95 [1.92, 1.99] | 1.15 [1.15, 1.16] | 0.95 [0.95, 0.95] | 0.86 [0.86, 0.87] |
| no_limit | inventory limit off | 1.98 [1.94, 2.02] | 1.14 [1.13, 1.14] | 0.95 [0.95, 0.95] | 0.84 [0.83, 0.85] |
| requote_off | re-join only when the touch moves | 1.39 [1.38, 1.40] | 1.07 [1.07, 1.07] | 0.98 [0.98, 0.98] | 0.93 [0.93, 0.94] |
| size_0.01 | size 0.01 BTC, limit 0.1 | 1.49 [1.47, 1.51] | 1.08 [1.08, 1.09] | 0.96 [0.96, 0.97] | 0.90 [0.89, 0.90] |

- **Inventory limit:** it binds 20.7% of live time under trade-through. Without it the
  through ratio moves from 0.86 to 0.84, so the limit does not drive the gap.
- **Requote off** isolates queue position: a quote is re-placed only when the touch
  moves. The touch bias falls to 1.39× and is still large. A likely reason for the
  difference (not verified): with requote on, touch can re-fill a fresh quote at the same level straight away, while the queue models put it at
  the back of the queue.
- **Size 0.01 BTC:** the touch bias falls to 1.49×. We have not decomposed why.
- **Block length:** 1, 5, 15 and 30 min blocks give the same point estimates. The
  intervals widen from [1.93, 1.97] to [1.90, 2.02] for the touch ratio (report, last
  table).

### Order-latency sweep

The probe's placements and cancels are delayed by a fixed order latency, and the headline
replay is repeated at each value. All sets come from the same frozen capture, so the last
two columns compare each latency with 0 ms on the same resampled blocks.

| order latency | touch / queue-prop filled qty | through / queue-prop filled qty | touch − queue-prop markout 1 s (bps) | queue-prop filled qty vs 0 ms | queue-prop Δ markout 1 s vs 0 ms (bps) |
|---|--:|--:|--:|--:|--:|
| 0 ms | 1.95 [1.92, 1.99] | 0.86 [0.86, 0.87] | 0.57 [0.55, 0.58] | 1 | 0 |
| 10 ms | 1.94 [1.91, 1.97] | 0.86 [0.86, 0.87] | 0.57 [0.56, 0.58] | 0.98 [0.97, 0.98] | −0.01 [−0.01, −0.01] |
| 50 ms | 1.91 [1.88, 1.95] | 0.86 [0.85, 0.87] | 0.58 [0.56, 0.59] | 0.89 [0.89, 0.89] | −0.03 [−0.04, −0.03] |
| 100 ms | 1.92 [1.88, 1.96] | 0.86 [0.85, 0.87] | 0.59 [0.58, 0.60] | 0.77 [0.77, 0.78] | −0.02 [−0.02, −0.01] |
| 150 ms | 1.94 [1.91, 1.99] | 0.86 [0.86, 0.87] | 0.60 [0.59, 0.61] | 0.68 [0.67, 0.69] | 0.00 [−0.00, 0.01] |
| 250 ms | 1.90 [1.86, 1.94] | 0.87 [0.87, 0.88] | 0.60 [0.59, 0.61] | 0.59 [0.58, 0.60] | 0.01 [−0.00, 0.02] |

- **The bias barely depends on latency** in this range. Touch fills about 1.9–1.95× what
  queue-prop fills, with about 0.6 bps better 1 s markouts, at every value.
- **Latency lowers fills for every model** by roughly the same factor. At 250 ms
  queue-prop fills 0.59 [0.58, 0.60] of what it fills at 0 ms.
- **Markouts hardly move**: queue-prop's 1 s markout changes by at most 0.03 bps. In this
  range latency costs fills, not fill quality.
- The latency applies to order entry only. The probe still sees the book at the
  exchange's event time; see Limits.

Reproduce: `scripts/run_replays.sh <capture> results 0,10,50,100,150,250`, then
`cd analysis && uv run fillbias-report ../results --out ../report` (about 9 min on a
laptop). The comparisons between models in the preliminary 1.47 h run of 15 Dec
(ratios, markout differences) agree with these within their wider intervals. Its absolute
fill rates and markouts do not (queue-prop 1 s markout −1.19 there, −1.07 here), as you
would expect from one afternoon.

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
| Inventory limit | 10x size | none | a guard; time at the limit is reported per model (first hour: ≤0.2% for touch and queue models, ~12% for trade-through, hence the no-limit row; full capture: ≤0.3% and 20.7%) |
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
  reported as a band. Measured over the full capture (45.3 h, `capcheck`), with receive
  time minus Binance's event time `E`:

  | | p5 | p50 | p95 | p99 |
  |---|--:|--:|--:|--:|
  | depth updates (ms) | 126 | 128 | 135 | 454 |
  | trades (ms) | 127 | 129 | 448 | 1467 |
  | clock-probe round trip (ms) | 233 | 238 | 660 | 688 |

  The lowest-RTT probe gives a clock offset of −1 ± 116 ms, so the median delay is about
  130 ms, known only to ±116 ms. Trades have a heavier tail than depth updates; we have
  not established why. The first 1.47 h (15 Dec) had much heavier tails (depth p95
  1476 ms), so the delay is not stable from one session to the next.
- **Feed delay is not simulated.** Replay runs on the exchange's event time, so the probe
  reacts to a book update the moment Binance stamps it. Our measured receive delay
  (about 128 ms median, with a heavier tail for trades, plus the clock band above) is not
  added. The order-latency sweep covers order entry only.
- **One venue, one symbol, under two days** of data: 15 Dec 11:23 to 17 Dec 08:43 UTC,
  44.57 of 45.33 h live (98.3%), no sequence gaps. Conclusions may not transfer to other
  regimes, venues or instruments.
- **The 24 h reconnect was not exercised live.** Binance documents that connections are
  closed after 24 h. Our longest connection lasted about 43 h and was never closed by the
  server. The reconnect + resync path is tested only with an injected gap (Recorder checks).
- **The strategy is a probe, not an edge.** It exists to expose fill-model bias. Its PnL
  is not evidence of anything tradable.
