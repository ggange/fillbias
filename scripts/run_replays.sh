#!/usr/bin/env bash
# Reproduce every replay behind the README results from one capture directory.
#
# Run set (decided 2026-12-15):
#   headline       requote on fill ON, size 0.001 BTC, inventory limit 10x size (0.01)
#   requote_off    robustness: re-join only when the touch moves
#   size_0.01      sensitivity: size 0.01 BTC, limit still 10x size (0.1)
# Every run covers all five fill models. Fees are 0 here; fills do not depend on the
# fee, so the analysis applies fee levels to the fills' notional afterwards.
#
# Usage: scripts/run_replays.sh <capture dir> <results dir> [latencies, default 0]
set -euo pipefail
DATA=${1:?capture dir}
OUT=${2:?results dir}
LAT=${3:-0}
cargo build --release -q -p replay
R=./target/release/replay
"$R" --data "$DATA" --out "$OUT/headline"    --latency-ms "$LAT" --size 0.001 --inventory-limit 0.01 --requote-on-fill true
"$R" --data "$DATA" --out "$OUT/requote_off" --latency-ms "$LAT" --size 0.001 --inventory-limit 0.01 --requote-on-fill false
"$R" --data "$DATA" --out "$OUT/size_0.01"   --latency-ms "$LAT" --size 0.01  --inventory-limit 0.1  --requote-on-fill true
