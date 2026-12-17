Headline set: size 0.001 BTC, requote on fill True, inventory limit 0.01 BTC, latency 0 ms. 44.57 live hours in 539 blocks of 5 min. Brackets: 95% block-bootstrap interval.

**Per model**

| model | filled qty / live h (quote sizes) | markout 1 s (bps) | markout 30 s (bps) | net PnL / notional, fee 0 bps (bps) | net PnL / notional, fee 7.5 bps (bps) | net PnL / notional, fee 10 bps (bps) | net PnL / live h, fee 0 bps (USDT) | net PnL / live h, fee 7.5 bps (USDT) | net PnL / live h, fee 10 bps (USDT) | time at inventory limit |
|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| touch | 7403 [7134, 7689] | -0.50 [-0.52, -0.48] | -0.56 [-0.58, -0.53] | -0.57 [-0.59, -0.54] | -8.07 [-8.09, -8.04] | -10.57 [-10.59, -10.54] | -18.7 [-19.9, -17.6] | -265.2 [-275.2, -255.6] | -347.4 [-360.6, -334.8] | 0.2% |
| queue-ahead | 4367 [4190, 4545] | -0.94 [-0.96, -0.91] | -1.06 [-1.10, -1.01] | -1.09 [-1.13, -1.06] | -8.59 [-8.63, -8.56] | -11.09 [-11.13, -11.06] | -21.2 [-22.4, -20.0] | -166.6 [-173.6, -159.7] | -215.0 [-224.0, -206.3] | 0.1% |
| queue-prop | 3788 [3617, 3958] | -1.07 [-1.09, -1.05] | -1.20 [-1.26, -1.15] | -1.24 [-1.28, -1.20] | -8.74 [-8.78, -8.70] | -11.24 [-11.28, -11.20] | -20.8 [-22.1, -19.6] | -146.9 [-153.7, -140.3] | -188.9 [-197.6, -180.4] | 0.0% |
| queue-behind | 3597 [3428, 3767] | -1.11 [-1.13, -1.09] | -1.24 [-1.30, -1.19] | -1.29 [-1.33, -1.24] | -8.79 [-8.83, -8.74] | -11.29 [-11.33, -11.24] | -20.6 [-21.8, -19.3] | -140.3 [-147.1, -133.7] | -180.2 [-188.7, -171.7] | 0.3% |
| through | 3270 [3112, 3428] | -1.22 [-1.23, -1.20] | -1.38 [-1.44, -1.32] | -1.41 [-1.46, -1.36] | -8.91 [-8.96, -8.86] | -11.41 [-11.46, -11.36] | -20.4 [-21.7, -19.2] | -129.2 [-135.7, -122.9] | -165.5 [-173.6, -157.6] | 20.7% |

**Paired against `queue-prop`** (same resampled blocks)

| model | filled qty ratio | Δ markout 1 s (bps) | Δ markout 5 s (bps) | Δ markout 30 s (bps) | Δ PnL / live h, fee 0 bps (USDT) | Δ PnL / live h, fee 7.5 bps (USDT) | Δ PnL / live h, fee 10 bps (USDT) |
|---|--:|--:|--:|--:|--:|--:|--:|
| touch | 1.95 [1.92, 1.99] | 0.57 [0.55, 0.58] | 0.62 [0.60, 0.64] | 0.64 [0.60, 0.69] | 2.1 [1.5, 2.7] | -118.3 [-122.5, -114.2] | -158.5 [-164.1, -152.9] |
| queue-ahead | 1.15 [1.15, 1.16] | 0.13 [0.13, 0.13] | 0.13 [0.13, 0.14] | 0.15 [0.13, 0.16] | -0.4 [-0.5, -0.2] | -19.6 [-20.2, -19.1] | -26.1 [-26.8, -25.3] |
| queue-behind | 0.95 [0.95, 0.95] | -0.05 [-0.05, -0.04] | -0.04 [-0.05, -0.04] | -0.04 [-0.05, -0.03] | 0.3 [0.2, 0.4] | 6.6 [6.4, 6.9] | 8.8 [8.4, 9.1] |
| through | 0.86 [0.86, 0.87] | -0.15 [-0.16, -0.14] | -0.15 [-0.16, -0.14] | -0.18 [-0.20, -0.15] | 0.4 [0.2, 0.7] | 17.7 [16.9, 18.5] | 23.4 [22.5, 24.5] |

**Gross PnL decomposition** (headline set, whole run including outages, USDT; spread captured + mid move afterwards = gross PnL marked to the last mid)

| model | spread captured | mid move after fill | gross PnL |
|---|--:|--:|--:|
| touch | 3.09 | -837.68 | -834.59 |
| queue-ahead | 2.35 | -947.48 | -945.13 |
| queue-prop | 2.22 | -932.18 | -929.96 |
| queue-behind | 2.17 | -920.29 | -918.12 |
| through | 2.02 | -911.83 | -909.81 |

**Robustness: filled-quantity ratio against `queue-prop` in each set**

| set | settings | touch | queue-ahead | queue-prop | queue-behind | through |
|---|--:|--:|--:|--:|--:|--:|
| headline | size 0.001, requote on, limit 0.01 | 1.95 [1.92, 1.99] | 1.15 [1.15, 1.16] | 1 | 0.95 [0.95, 0.95] | 0.86 [0.86, 0.87] |
| no_limit | size 0.001, requote on, limit none | 1.98 [1.94, 2.02] | 1.14 [1.13, 1.14] | 1 | 0.95 [0.95, 0.95] | 0.84 [0.83, 0.85] |
| requote_off | size 0.001, requote off, limit 0.01 | 1.39 [1.38, 1.40] | 1.07 [1.07, 1.07] | 1 | 0.98 [0.98, 0.98] | 0.93 [0.93, 0.94] |
| size_0.01 | size 0.01, requote on, limit 0.1 | 1.49 [1.47, 1.51] | 1.08 [1.08, 1.09] | 1 | 0.96 [0.96, 0.97] | 0.90 [0.89, 0.90] |
| latency_10ms | size 0.001, requote on, limit 0.01, latency 10 ms | 1.94 [1.91, 1.97] | 1.16 [1.15, 1.16] | 1 | 0.95 [0.95, 0.95] | 0.86 [0.86, 0.87] |
| latency_50ms | size 0.001, requote on, limit 0.01, latency 50 ms | 1.91 [1.88, 1.95] | 1.17 [1.16, 1.18] | 1 | 0.95 [0.94, 0.95] | 0.86 [0.85, 0.87] |
| latency_100ms | size 0.001, requote on, limit 0.01, latency 100 ms | 1.92 [1.88, 1.96] | 1.17 [1.17, 1.18] | 1 | 0.94 [0.94, 0.95] | 0.86 [0.85, 0.87] |
| latency_150ms | size 0.001, requote on, limit 0.01, latency 150 ms | 1.94 [1.91, 1.99] | 1.18 [1.17, 1.19] | 1 | 0.94 [0.94, 0.94] | 0.86 [0.86, 0.87] |
| latency_250ms | size 0.001, requote on, limit 0.01, latency 250 ms | 1.90 [1.86, 1.94] | 1.18 [1.17, 1.19] | 1 | 0.94 [0.94, 0.94] | 0.87 [0.87, 0.88] |

**Order-latency sweep** (headline settings; latency added to placements and cancels, on top of the real feed delay, which is not simulated)

| order latency | touch / ref filled qty | through / ref filled qty | touch − ref markout 1 s (bps) | queue-prop filled qty / live h | queue-prop filled qty vs 0 ms (paired) | queue-prop Δ markout 1 s vs 0 ms (bps, paired) |
|---|--:|--:|--:|--:|--:|--:|
| 0 ms (headline) | 1.95 [1.92, 1.99] | 0.86 [0.86, 0.87] | 0.57 [0.55, 0.58] | 3788 [3617, 3958] | 1 | 0 |
| 10 ms (latency_10ms) | 1.94 [1.91, 1.97] | 0.86 [0.86, 0.87] | 0.57 [0.56, 0.58] | 3698 [3529, 3866] | 0.98 [0.97, 0.98] | -0.01 [-0.01, -0.01] |
| 50 ms (latency_50ms) | 1.91 [1.88, 1.95] | 0.86 [0.85, 0.87] | 0.58 [0.56, 0.59] | 3379 [3222, 3536] | 0.89 [0.89, 0.89] | -0.03 [-0.04, -0.03] |
| 100 ms (latency_100ms) | 1.92 [1.88, 1.96] | 0.86 [0.85, 0.87] | 0.59 [0.58, 0.60] | 2924 [2797, 3052] | 0.77 [0.77, 0.78] | -0.02 [-0.02, -0.01] |
| 150 ms (latency_150ms) | 1.94 [1.91, 1.99] | 0.86 [0.86, 0.87] | 0.60 [0.59, 0.61] | 2576 [2471, 2683] | 0.68 [0.67, 0.69] | 0.00 [-0.00, 0.01] |
| 250 ms (latency_250ms) | 1.90 [1.86, 1.94] | 0.87 [0.87, 0.88] | 0.60 [0.59, 0.61] | 2243 [2163, 2327] | 0.59 [0.58, 0.60] | 0.01 [-0.00, 0.02] |

**Block-length sensitivity** (headline set)

| statistic | 1 min (n=2679) | 5 min (n=539) | 15 min (n=181) | 30 min (n=92) |
|---|--:|--:|--:|--:|
| touch / ref filled qty | 1.95 [1.93, 1.97] | 1.95 [1.92, 1.99] | 1.95 [1.91, 2.00] | 1.95 [1.90, 2.02] |
| through / ref filled qty | 0.86 [0.86, 0.87] | 0.86 [0.86, 0.87] | 0.86 [0.85, 0.87] | 0.86 [0.85, 0.87] |
| touch − ref markout 1 s, bps | 0.57 [0.56, 0.57] | 0.57 [0.55, 0.58] | 0.57 [0.55, 0.58] | 0.57 [0.55, 0.58] |
| queue-prop markout 30 s, bps | -1.20 [-1.25, -1.15] | -1.20 [-1.26, -1.15] | -1.20 [-1.26, -1.14] | -1.20 [-1.25, -1.15] |
