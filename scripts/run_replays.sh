#!/usr/bin/env bash
# Reproduce every replay behind the README results from one capture directory.
#
# Run set (decided 2026-12-15):
#   headline       requote on fill ON, size 0.001 BTC, inventory limit 10x size (0.01)
#   requote_off    robustness: re-join only when the touch moves
#   size_0.01      sensitivity: size 0.01 BTC, limit still 10x size (0.1)
#   no_limit       robustness: no inventory limit. The limit binds ~12% of live time under
#                  trade-through (<=0.2% for the other models), so this checks it does not
#                  drive the through/queue gap.
# Every run covers all five fill models. Fees are 0 here; fills do not depend on the
# fee, so the analysis applies fee levels to the fills' notional afterwards.
#
# Latency sweep: the first latency is used for the four sets above; each further one adds
# a set latency_<n>ms with the headline settings. One latency per set, because the
# report compares models within a set.
#
# Usage: scripts/run_replays.sh <capture dir> <results dir> [latencies in ms, default 0, e.g. 0,10,50]
set -euo pipefail
DATA=${1:?capture dir}
OUT=${2:?results dir}
IFS=, read -r -a LATS <<< "${3:-0}"
LAT=${LATS[0]}
cargo build --release -q -p replay
R=./target/release/replay
"$R" --data "$DATA" --out "$OUT/headline"    --latency-ms "$LAT" --size 0.001 --inventory-limit 0.01 --requote-on-fill true
"$R" --data "$DATA" --out "$OUT/requote_off" --latency-ms "$LAT" --size 0.001 --inventory-limit 0.01 --requote-on-fill false
"$R" --data "$DATA" --out "$OUT/size_0.01"   --latency-ms "$LAT" --size 0.01  --inventory-limit 0.1  --requote-on-fill true
"$R" --data "$DATA" --out "$OUT/no_limit"    --latency-ms "$LAT" --size 0.001 --inventory-limit none --requote-on-fill true
for L in "${LATS[@]:1}"; do
  "$R" --data "$DATA" --out "$OUT/latency_${L}ms" --latency-ms "$L" --size 0.001 --inventory-limit 0.01 --requote-on-fill true
done
