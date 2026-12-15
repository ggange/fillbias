//! `recorder capcheck <files or dirs>`: integrity report for raw captures.
//!
//! Re-runs the exact book-sync state machine used live (and later by replay) over the
//! raw records, independent of what the recorder concluded at the time, and reports:
//! - file integrity: truncated tails, `seq` continuity per run;
//! - connections, disconnect reasons, gaps (as the recorder logged them and as the
//!   replayed sync finds them), step-4 refetches, crossed books, stale events;
//! - coverage: share of wall time each symbol's book was live, and the longest
//!   unsynced intervals;
//! - receive delay `recv − E` quantiles, and the clock-probe offset `serverTime − mid`
//!   with its ±RTT/2 uncertainty, from which the exchange-to-receive delay is bounded.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fillbias_core::capture::{CaptureReader, FILE_EXT};
use fillbias_core::events::{CapEvent, meta_type, parse_record};
use fillbias_core::sync::{BookSync, SyncStep};

fn collect(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    fn walk(p: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
        if p.is_dir() {
            for e in std::fs::read_dir(p).with_context(|| p.display().to_string())? {
                walk(&e?.path(), out)?;
            }
        } else if p.to_string_lossy().ends_with(FILE_EXT) {
            out.push(p.to_owned());
        }
        Ok(())
    }
    for p in paths {
        walk(p, &mut out)?;
    }
    // Names are `<YYYYMMDDTHHZ>_<run id>`: sorting by file name is chronological.
    out.sort_by_key(|p| p.file_name().map(|n| n.to_owned()));
    Ok(out)
}

fn quantiles(v: &mut [f64]) -> String {
    if v.is_empty() {
        return "n/a".into();
    }
    v.sort_by(f64::total_cmp);
    let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
    format!(
        "p5 {:.1}  p50 {:.1}  p95 {:.1}  p99 {:.1}  (n={})",
        q(0.05),
        q(0.5),
        q(0.95),
        q(0.99),
        v.len()
    )
}

#[derive(Default)]
struct Report {
    files: usize,
    truncated: Vec<String>,
    records: u64,
    malformed: u64,
    parse_errors: u64,
    seq_breaks: Vec<String>,
    meta: BTreeMap<String, u64>,
    disconnect_reasons: BTreeMap<String, u64>,
    depth: u64,
    trades: u64,
    trade_id_jumps: u64,
    replay_synced: u64,
    replay_too_old: u64,
    replay_gaps: u64,
    replay_stale: u64,
    replay_crossed: u64,
    delay_depth_ms: Vec<f64>,
    delay_trade_ms: Vec<f64>,
    clock: Vec<(f64, f64)>, // (offset_ms, rtt_ms)
    first_ns: Option<i64>,
    last_ns: i64,
    live_ns: HashMap<String, i64>,
    unsynced: Vec<(i64, i64, String)>,
}

pub fn run(paths: &[PathBuf]) -> Result<()> {
    let files = collect(paths)?;
    anyhow::ensure!(!files.is_empty(), "no *.{FILE_EXT} files found");
    let mut r = Report::default();
    let mut run_id = String::new();
    let mut last_seq: HashMap<String, u64> = HashMap::new();
    // Keyed by (run, conn, symbol): connection numbers restart in each run.
    let mut books: HashMap<(String, u32, String), BookSync> = HashMap::new();
    let mut live_since: HashMap<(String, u32, String), i64> = HashMap::new();
    let mut down_since: HashMap<String, i64> = HashMap::new();
    let mut last_trade: HashMap<(String, u32, String), u64> = HashMap::new();

    // Close a live interval (book stopped being trustworthy at `t`).
    let end_live = |key: &(String, u32, String),
                    t: i64,
                    live_since: &mut HashMap<(String, u32, String), i64>,
                    down_since: &mut HashMap<String, i64>,
                    r: &mut Report| {
        if let Some(s) = live_since.remove(key) {
            *r.live_ns.entry(key.2.clone()).or_default() += t - s;
            down_since.insert(key.2.clone(), t);
        }
    };

    for f in &files {
        r.files += 1;
        let mut rd = CaptureReader::open(f).with_context(|| f.display().to_string())?;
        for rec in rd.by_ref() {
            let rec = match rec {
                Ok(x) => x,
                Err(e) => {
                    r.malformed += 1;
                    eprintln!("{}: {e}", f.display());
                    continue;
                }
            };
            r.records += 1;
            r.first_ns.get_or_insert(rec.recv_ns);
            r.last_ns = r.last_ns.max(rec.recv_ns);
            let ev = match parse_record(&rec) {
                Ok(ev) => ev,
                Err(_) => {
                    r.parse_errors += 1;
                    continue;
                }
            };
            if let CapEvent::Meta(m) = &ev
                && meta_type(m) == "file_header"
            {
                run_id = m["run_id"].as_str().unwrap_or("?").to_owned();
            }
            if let Some(prev) = last_seq.insert(run_id.clone(), rec.seq)
                && rec.seq != prev + 1
            {
                r.seq_breaks.push(format!(
                    "{}: seq {} after {}",
                    f.file_name().unwrap_or_default().to_string_lossy(),
                    rec.seq,
                    prev
                ));
            }
            let t = rec.recv_ns;
            match ev {
                CapEvent::Meta(m) => {
                    let ty = meta_type(&m).to_owned();
                    *r.meta.entry(ty.clone()).or_default() += 1;
                    match ty.as_str() {
                        "disconnect" => {
                            let reason = m["reason"].as_str().unwrap_or("?");
                            // Bucket error texts by their first few words.
                            let short: String = reason
                                .split_whitespace()
                                .take(4)
                                .collect::<Vec<_>>()
                                .join(" ");
                            *r.disconnect_reasons.entry(short).or_default() += 1;
                            let keys: Vec<_> = books
                                .keys()
                                .filter(|k| k.0 == run_id && k.1 == rec.conn)
                                .cloned()
                                .collect();
                            for k in keys {
                                end_live(&k, t, &mut live_since, &mut down_since, &mut r);
                                books.remove(&k);
                            }
                        }
                        "clock" => {
                            if let (Some(s), Some(a), Some(b)) = (
                                m["server_ms"].as_f64(),
                                m["t_send_ns"].as_f64(),
                                m["t_recv_ns"].as_f64(),
                            ) {
                                r.clock.push((s - (a + b) / 2e6, (b - a) / 1e6));
                            }
                        }
                        _ => {}
                    }
                }
                CapEvent::Depth(d) => {
                    r.depth += 1;
                    r.delay_depth_ms
                        .push((t / 1000 - d.event_time) as f64 / 1000.0);
                    let key = (run_id.clone(), rec.conn, d.symbol.clone());
                    let sync = books.entry(key.clone()).or_default();
                    match sync.on_depth(d) {
                        SyncStep::Gap { .. } => {
                            r.replay_gaps += 1;
                            end_live(&key, t, &mut live_since, &mut down_since, &mut r);
                        }
                        SyncStep::Stale => r.replay_stale += 1,
                        SyncStep::Applied if sync.book().is_some_and(|b| b.is_crossed()) => {
                            r.replay_crossed += 1;
                        }
                        _ => {}
                    }
                }
                CapEvent::Snapshot { symbol, snapshot } => {
                    let key = (run_id.clone(), rec.conn, symbol.clone());
                    match books.entry(key.clone()).or_default().on_snapshot(&snapshot) {
                        SyncStep::Synced { .. } => {
                            r.replay_synced += 1;
                            live_since.insert(key, t);
                            let from = down_since
                                .remove(&symbol)
                                .unwrap_or(r.first_ns.unwrap_or(t));
                            r.unsynced.push((from, t, symbol));
                        }
                        SyncStep::SnapshotTooOld { .. } => r.replay_too_old += 1,
                        SyncStep::Gap { .. } => r.replay_gaps += 1,
                        _ => {}
                    }
                }
                CapEvent::Trade(tr) => {
                    r.trades += 1;
                    r.delay_trade_ms
                        .push((t / 1000 - tr.event_time) as f64 / 1000.0);
                    let key = (run_id.clone(), rec.conn, tr.symbol.clone());
                    if let Some(p) = last_trade.insert(key, tr.id)
                        && tr.id != p + 1
                    {
                        r.trade_id_jumps += 1;
                    }
                }
                CapEvent::ServerShutdown | CapEvent::Other => {}
            }
        }
        if let Some(why) = rd.truncated() {
            r.truncated.push(format!("{}: {why}", f.display()));
        }
    }
    let end = r.last_ns;
    let keys: Vec<_> = live_since.keys().cloned().collect();
    for k in keys {
        end_live(&k, end, &mut live_since, &mut down_since, &mut r);
    }
    print(&mut r);
    Ok(())
}

fn print(r: &mut Report) {
    let span_s = (r.last_ns - r.first_ns.unwrap_or(r.last_ns)) as f64 / 1e9;
    println!("== files");
    println!(
        "  {} files, {} records, span {:.2} h",
        r.files,
        r.records,
        span_s / 3600.0
    );
    println!(
        "  malformed lines: {}   unparseable payloads: {}",
        r.malformed, r.parse_errors
    );
    println!("  truncated tails: {}", r.truncated.len());
    for t in &r.truncated {
        println!("    {t}");
    }
    println!("  seq breaks: {}", r.seq_breaks.len());
    for s in r.seq_breaks.iter().take(10) {
        println!("    {s}");
    }
    println!("== stream");
    println!(
        "  depth {} ({:.2}/s)   trades {} ({:.2}/s)   trade-id jumps {} (heuristic)",
        r.depth,
        r.depth as f64 / span_s.max(1e-9),
        r.trades,
        r.trades as f64 / span_s.max(1e-9),
        r.trade_id_jumps
    );
    println!("  meta records: {:?}", r.meta);
    println!("  disconnect reasons: {:?}", r.disconnect_reasons);
    println!("== book sync (replayed from raw)");
    println!(
        "  synced {}   snapshot too old {}   gaps {}   stale {}   crossed-after-apply {}",
        r.replay_synced, r.replay_too_old, r.replay_gaps, r.replay_stale, r.replay_crossed
    );
    let logged = r.meta.get("gap").copied().unwrap_or(0);
    println!("  gaps logged live by recorder: {logged} (should equal replayed gaps)");
    for (sym, ns) in &r.live_ns {
        println!(
            "  {sym}: live {:.3} h of {:.3} h ({:.2}%)",
            *ns as f64 / 3.6e12,
            span_s / 3600.0,
            100.0 * *ns as f64 / 1e9 / span_s.max(1e-9)
        );
    }
    r.unsynced.sort_by_key(|(a, b, _)| a - b);
    println!("  longest unsynced intervals:");
    for (a, b, s) in r.unsynced.iter().take(10) {
        println!(
            "    {s} {} → {}  ({:.2} s)",
            fillbias_core::time::Utc::from_ns(*a).second_stamp(),
            fillbias_core::time::Utc::from_ns(*b).second_stamp(),
            (b - a) as f64 / 1e9
        );
    }
    println!("== timing (ms)");
    println!("  recv − E, depth:  {}", quantiles(&mut r.delay_depth_ms));
    println!("  recv − E, trades: {}", quantiles(&mut r.delay_trade_ms));
    if !r.clock.is_empty() {
        let mut off: Vec<f64> = r.clock.iter().map(|c| c.0).collect();
        let mut rtt: Vec<f64> = r.clock.iter().map(|c| c.1).collect();
        let best = r.clock.iter().min_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
        println!(
            "  clock offset (serverTime − local mid): {}",
            quantiles(&mut off)
        );
        println!(
            "  probe RTT:                              {}",
            quantiles(&mut rtt)
        );
        println!(
            "  min-RTT probe: offset {:.1} ms ± {:.1} ms (±RTT/2; path asymmetry unknown)",
            best.0,
            best.1 / 2.0
        );
        println!("  ⇒ exchange-to-receive delay ≈ (recv − E) + offset; the ± band above applies");
    }
}
