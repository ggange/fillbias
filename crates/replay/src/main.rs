//! fillbias replay: raw capture → book sync → probe strategy × fill models → Parquet.
//!
//! All logic lives in `fillbias-core` (pure and deterministic); this binary only reads
//! files, wires the pipeline, and writes outputs:
//! - `<out>/<run>.parquet`: one row per fill, with spread captured and markouts;
//! - `<out>/mid_1s.parquet`: mid on a 1 s grid (null while the book was lost);
//! - `<out>/summary.json`: inputs, feed statistics, live intervals, per-run totals.
//!
//! Determinism: the same inputs and arguments give byte-identical outputs. Nothing
//! depends on wall-clock time, hash-map order or thread scheduling, and the Parquet
//! `created_by` field is fixed. The test at the bottom checks this.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use arrow::array::{ArrayRef, Float64Array, Int64Array, StringArray, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use clap::Parser;
use fillbias_core::accounting::bps_to_mbp;
use fillbias_core::capture::{CaptureReader, collect_files};
use fillbias_core::events::{CapEvent, meta_type, parse_record};
use fillbias_core::feed::{Feed, FeedStats, SimEvent};
use fillbias_core::fill::ModelKind;
use fillbias_core::fixed::{Qty, SCALE, Side};
use fillbias_core::sim::{HORIZON_NAMES, PnlParts, Sim, SimOutput};
use fillbias_core::strategy::{ProbeConfig, Run};
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use serde_json::json;

#[derive(Parser, Debug, Clone)]
#[command(version, about)]
struct Args {
    /// Capture files or directories (searched recursively for *.fbcap.zst).
    #[arg(long, required = true, num_args = 1..)]
    data: Vec<PathBuf>,
    /// Output directory (created; existing run files are overwritten).
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value = "BTCUSDT")]
    symbol: String,
    /// Quote size per side, base units.
    #[arg(long, default_value = "0.001")]
    size: String,
    /// Fill models to run.
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "touch,queue-ahead,queue-prop,queue-behind,through"
    )]
    models: Vec<String>,
    /// Order latencies to run, ms.
    #[arg(long, value_delimiter = ',', default_value = "0")]
    latency_ms: Vec<u32>,
    /// Maker fees to run, bps (negative = rebate).
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "0",
        allow_hyphen_values = true
    )]
    fee_bps: Vec<f64>,
    /// Max absolute position, base units, or "none".
    #[arg(long, default_value = "0.01")]
    inventory_limit: String,
    /// Re-join immediately after a full fill (else wait for the touch to move).
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    requote_on_fill: bool,
    /// Reorder window for merging trades and depth in exchange time, ms.
    #[arg(long, default_value_t = 10_000)]
    reorder_window_ms: i64,
}

fn build_runs(a: &Args) -> Result<Vec<Run>> {
    let size = Qty::parse(&a.size).context("--size")?;
    ensure!(size.0 > 0, "--size must be positive");
    let inventory_limit = match a.inventory_limit.as_str() {
        "none" => None,
        s => Some(Qty::parse(s).context("--inventory-limit")?),
    };
    let mut runs = Vec::new();
    for m in &a.models {
        let kind = ModelKind::parse(m).with_context(|| format!("unknown model {m:?}"))?;
        for &lat in &a.latency_ms {
            for &fee in &a.fee_bps {
                let cfg = ProbeConfig {
                    size,
                    inventory_limit,
                    latency_us: i64::from(lat) * 1000,
                    requote_on_fill: a.requote_on_fill,
                    fee_mbp: bps_to_mbp(fee),
                };
                let name = format!("{m}_lat{lat}ms_fee{fee}bps");
                runs.push(Run::new(name, cfg, kind.build()));
            }
        }
    }
    Ok(runs)
}

struct Replayed {
    out: SimOutput,
    stats: FeedStats,
    files: Vec<PathBuf>,
    events: u64,
}

fn replay(a: &Args) -> Result<Replayed> {
    let files = collect_files(&a.data)?;
    ensure!(!files.is_empty(), "no capture files found");
    let mut feed = Feed::new(&a.symbol, a.reorder_window_ms * 1000);
    let mut sim = Sim::new(build_runs(a)?);
    let mut buf = Vec::new();
    let mut events = 0u64;
    let mut drain = |buf: &mut Vec<SimEvent>, sim: &mut Sim| {
        events += buf.len() as u64;
        for ev in buf.drain(..) {
            sim.on_event(ev);
        }
    };
    for f in &files {
        eprintln!("replay: {}", f.display());
        let mut rd = CaptureReader::open(f).with_context(|| f.display().to_string())?;
        for rec in rd.by_ref() {
            let rec = rec?;
            if let Ok(CapEvent::Meta(m)) = parse_record(&rec)
                && meta_type(&m) == "file_header"
            {
                let url = m["run"]["stream_url"].as_str().unwrap_or("");
                if !url.contains("timeUnit=MICROSECOND") {
                    bail!(
                        "{}: not recorded with timeUnit=MICROSECOND ({url})",
                        f.display()
                    );
                }
            }
            feed.push_record(&rec, &mut buf);
            drain(&mut buf, &mut sim);
        }
        if let Some(why) = rd.truncated() {
            eprintln!("replay: note: {}: {why}", f.display());
        }
    }
    feed.finish(&mut buf);
    drain(&mut buf, &mut sim);
    Ok(Replayed {
        out: sim.finish(),
        stats: feed.stats.clone(),
        files,
        events,
    })
}

fn f64_e8(v: i64) -> f64 {
    v as f64 / SCALE as f64
}
fn f64_e16(v: i128) -> f64 {
    v as f64 / (SCALE as f64 * SCALE as f64)
}

fn parquet_bytes(batch: &RecordBatch, meta: Vec<KeyValue>) -> Result<Vec<u8>> {
    let props = WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::try_new(3)?))
        .set_created_by("fillbias-replay".into())
        .set_key_value_metadata(Some(meta))
        .build();
    let mut out = Vec::new();
    let mut w = ArrowWriter::try_new(&mut out, batch.schema(), Some(props))?;
    w.write(batch)?;
    w.close()?;
    Ok(out)
}

fn fills_batch(o: &fillbias_core::sim::RunOutput) -> Result<RecordBatch> {
    let rows = &o.rows;
    let col_f = |f: &dyn Fn(&fillbias_core::sim::FillRow) -> Option<f64>| -> ArrayRef {
        Arc::new(rows.iter().map(f).collect::<Float64Array>())
    };
    let mut fields = vec![
        Field::new("t_us", DataType::Int64, false),
        Field::new("order_id", DataType::UInt64, false),
        Field::new("side", DataType::Utf8, false),
        Field::new("px", DataType::Float64, false),
        Field::new("qty", DataType::Float64, false),
        Field::new("px_e8", DataType::Int64, false),
        Field::new("qty_e8", DataType::Int64, false),
        Field::new("notional", DataType::Float64, false),
        Field::new("fee", DataType::Float64, false),
        Field::new("position_after", DataType::Float64, false),
        Field::new("mid", DataType::Float64, true),
        Field::new("spread_captured_bps", DataType::Float64, true),
        Field::new("book_spread_bps", DataType::Float64, true),
    ];
    let mut cols: Vec<ArrayRef> = vec![
        Arc::new(rows.iter().map(|r| r.fill.t_us).collect::<Int64Array>()),
        Arc::new(
            rows.iter()
                .map(|r| r.fill.order_id)
                .collect::<UInt64Array>(),
        ),
        Arc::new(
            rows.iter()
                .map(|r| match r.fill.side {
                    Side::Bid => "buy",
                    Side::Ask => "sell",
                })
                .map(Some)
                .collect::<StringArray>(),
        ),
        col_f(&|r| Some(r.fill.px.as_f64())),
        col_f(&|r| Some(r.fill.qty.as_f64())),
        Arc::new(rows.iter().map(|r| r.fill.px.0).collect::<Int64Array>()),
        Arc::new(rows.iter().map(|r| r.fill.qty.0).collect::<Int64Array>()),
        col_f(&|r| Some(f64_e16(r.fill.px.notional(r.fill.qty)))),
        col_f(&|r| Some(f64_e16(r.fill.fee_e16))),
        col_f(&|r| Some(f64_e8(r.fill.position_after))),
        col_f(&|r| r.fill.mid_x2.map(|m| f64_e8(m) / 2.0)),
        col_f(&|r| r.spread_captured_bps),
        col_f(&|r| r.book_spread_bps),
    ];
    for (i, h) in HORIZON_NAMES.iter().enumerate() {
        fields.push(Field::new(
            format!("markout_{h}_bps"),
            DataType::Float64,
            true,
        ));
        cols.push(col_f(&|r| r.markout_bps[i]));
    }
    Ok(RecordBatch::try_new(Arc::new(Schema::new(fields)), cols)?)
}

fn write_outputs(a: &Args, r: &Replayed) -> Result<serde_json::Value> {
    std::fs::create_dir_all(&a.out)?;
    let mut runs_json = Vec::new();
    let last_mid = r.out.mids.last_live();
    for o in &r.out.runs {
        let run = &o.run;
        let cfg = &run.cfg;
        let cfg_json = json!({
            "model": run.model_name(), "size": cfg.size.to_string(),
            "inventory_limit": cfg.inventory_limit.map(|q| q.to_string()),
            "latency_us": cfg.latency_us, "requote_on_fill": cfg.requote_on_fill,
            "fee_mbp": cfg.fee_mbp, "symbol": a.symbol,
        });
        let bytes = parquet_bytes(
            &fills_batch(o)?,
            vec![
                KeyValue::new("run".into(), run.name.clone()),
                KeyValue::new("config".into(), cfg_json.to_string()),
            ],
        )?;
        std::fs::write(a.out.join(format!("{}.parquet", run.name)), bytes)?;
        let acct = &run.acct;
        // Mark to the last mid seen while the book was live (a clean shutdown ends unsynced).
        let mtm =
            last_mid.map(|m| f64_e16(acct.cash_e16) + f64_e8(acct.position) * f64_e8(m) / 2.0);
        // Gross PnL to the last mid = spread captured + mid move afterwards (R5.7).
        let parts = last_mid.map(|m| PnlParts::new(&run.fills, m));
        runs_json.push(json!({
            "name": run.name, "config": cfg_json,
            "orders_placed": run.orders_placed, "post_only_rejects": run.post_only_rejects,
            "fills": acct.n_fills, "volume": f64_e8(acct.volume),
            "final_position": f64_e8(acct.position), "cash": f64_e16(acct.cash_e16),
            "fees": f64_e16(acct.fees_e16), "pnl_mtm_last_mid": mtm,
            "pnl_spread_captured": parts.map(|p| f64_e16(p.spread_x2) / 2.0),
            "pnl_mid_move": parts.map(|p| f64_e16(p.mid_move_x2) / 2.0),
        }));
    }
    let grid = r.out.mids.sample(1_000_000);
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("t_us", DataType::Int64, false),
            Field::new("mid", DataType::Float64, true),
        ])),
        vec![
            Arc::new(grid.iter().map(|g| g.0).collect::<Int64Array>()),
            Arc::new(
                grid.iter()
                    .map(|g| g.1.map(|m| f64_e8(m) / 2.0))
                    .collect::<Float64Array>(),
            ),
        ],
    )?;
    std::fs::write(a.out.join("mid_1s.parquet"), parquet_bytes(&batch, vec![])?)?;

    let s = &r.stats;
    let live_us: i64 = r.out.live_intervals.iter().map(|(a, b)| b - a).sum();
    let summary = json!({
        "symbol": a.symbol,
        "inputs": r.files.iter().map(|f| f.file_name().unwrap_or_default().to_string_lossy().into_owned()).collect::<Vec<_>>(),
        "sim_events": r.events,
        "feed": {
            "records": s.records, "unparseable": s.unparseable, "depth_applied": s.depth_applied,
            "trades": s.trades, "duplicate_trades": s.duplicate_trades, "resets": s.resets,
            "losses": s.losses, "gaps": s.gaps, "late_events": s.late,
            "depth_clamped_to_reset": s.depth_clamped_to_reset,
            "trades_before_reset": s.trades_before_reset,
            "max_lateness_us": s.max_lateness_us, "reorder_window_ms": a.reorder_window_ms,
        },
        "live_intervals_us": r.out.live_intervals,
        "live_hours": live_us as f64 / 3.6e9,
        "markout_horizons": HORIZON_NAMES,
        "runs": runs_json,
    });
    std::fs::write(
        a.out.join("summary.json"),
        serde_json::to_string_pretty(&summary)? + "\n",
    )?;
    Ok(summary)
}

fn run(a: &Args) -> Result<serde_json::Value> {
    let r = replay(a)?;
    write_outputs(a, &r)
}

fn main() -> Result<()> {
    let a = Args::parse();
    let summary = run(&a)?;
    eprintln!(
        "replay: {} live hours; late events {}; outputs in {}",
        summary["live_hours"],
        summary["feed"]["late_events"],
        Path::new(&a.out).display()
    );
    for r in summary["runs"].as_array().into_iter().flatten() {
        eprintln!(
            "  {:<34} fills {:>7}",
            r["name"].as_str().unwrap_or(""),
            r["fills"]
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fillbias_core::synth::{SynthParams, synth_records};
    use std::io::Write;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fillbias-replay-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// FNV-1a over (file name, bytes) of every output file, in name order.
    fn hash_dir(d: &Path) -> u64 {
        let mut names: Vec<_> = std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        names.sort();
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for p in names {
            let bytes = std::fs::read(&p).unwrap();
            for b in p
                .file_name()
                .unwrap()
                .as_encoded_bytes()
                .iter()
                .chain(&bytes)
            {
                h ^= u64::from(*b);
                h = h.wrapping_mul(0x100_0000_01b3);
            }
        }
        h
    }

    fn write_capture(dir: &Path) {
        let recs = synth_records(&SynthParams {
            seed: 42,
            steps: 3000,
            trades_per_step: 4,
            loss_pct: 0,
        });
        let f = std::fs::File::create(dir.join("20261215T10Z_synth.fbcap.zst")).unwrap();
        let mut enc = zstd_encoder(f);
        let mut line = Vec::new();
        for r in recs {
            line.clear();
            r.encode_into(&mut line);
            enc.write_all(&line).unwrap();
        }
        enc.finish().unwrap();
    }

    fn zstd_encoder(f: std::fs::File) -> zstd::Encoder<'static, std::fs::File> {
        zstd::Encoder::new(f, 3).unwrap()
    }

    fn args(data: &Path, out: &Path) -> Args {
        Args::parse_from([
            "replay",
            "--data",
            data.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--symbol",
            "SYN",
            "--size",
            "0.00000003",
            "--inventory-limit",
            "0.00000012",
            "--latency-ms",
            "0,50",
        ])
    }

    #[test]
    fn replay_is_byte_identical_across_runs() {
        let data = tmp("data");
        write_capture(&data);
        let (o1, o2) = (tmp("out1"), tmp("out2"));
        let s1 = run(&args(&data, &o1)).unwrap();
        let s2 = run(&args(&data, &o2)).unwrap();
        assert_eq!(s1, s2);
        let (h1, h2) = (hash_dir(&o1), hash_dir(&o2));
        eprintln!("output hash {h1:016x}");
        eprintln!("feed {} live {}", s1["feed"], s1["live_intervals_us"]);
        assert_eq!(h1, h2, "outputs differ between identical runs");
        // Non-trivial: the reorder buffer had work, and every run produced fills.
        assert_eq!(s1["feed"]["late_events"], 0);
        assert_eq!(s1["feed"]["resets"], 1);
        let runs = s1["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 10);
        assert!(
            runs.iter().all(|r| r["fills"].as_u64().unwrap() > 0),
            "{runs:?}"
        );
        for d in [data, o1, o2] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }
}
