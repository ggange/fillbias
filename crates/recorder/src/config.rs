//! Command-line configuration. The whole `RecordArgs` struct is serialized into every
//! capture file header, so a file always says how it was recorded.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use serde::Serialize;

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Record Binance spot diff-depth + trades verbatim; check captures."
)]
pub struct Cli {
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Record until Ctrl-C / SIGTERM.
    Record(RecordArgs),
    /// Integrity report: replays the book sync over raw capture files or directories.
    Capcheck {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
}

#[derive(Args, Debug, Clone, Serialize)]
pub struct RecordArgs {
    /// Symbols, comma-separated, e.g. BTCUSDT,ETHUSDT.
    #[arg(long, value_delimiter = ',', default_value = "BTCUSDT")]
    pub symbols: Vec<String>,
    /// Root directory for captures; files go to <data-dir>/binance/YYYY-MM-DD/.
    #[arg(long)]
    pub data_dir: PathBuf,
    #[arg(long, default_value = "wss://stream.binance.com:9443")]
    pub ws_base: String,
    #[arg(long, default_value = "https://api.binance.com")]
    pub rest_base: String,
    /// REST snapshot depth (max 7500; 5000 = weight 250).
    #[arg(long, default_value_t = 5000)]
    pub snapshot_limit: u32,
    /// Diff-depth update speed: 100ms or 1000ms.
    #[arg(long, default_value = "100ms", value_parser = ["100ms", "1000ms"])]
    pub depth_speed: String,
    /// Seconds between clock-offset probes.
    #[arg(long, default_value_t = 60)]
    pub clock_probe_secs: u64,
    /// Debug: after this many seconds on a connection, drop one depth frame (once per
    /// run) to exercise gap → reconnect → resync. Recorded as an `injected_drop` meta.
    #[arg(long, hide = true)]
    pub inject_gap_after_secs: Option<u64>,
}

impl RecordArgs {
    pub fn validate(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.symbols.is_empty(), "need at least one symbol");
        for s in &mut self.symbols {
            *s = s.trim().to_uppercase();
            anyhow::ensure!(
                !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()),
                "bad symbol {s:?}"
            );
        }
        // Two streams per symbol; Binance allows 1024 per connection.
        anyhow::ensure!(self.symbols.len() * 2 <= 1024, "too many symbols");
        anyhow::ensure!(
            (1..=7500).contains(&self.snapshot_limit),
            "snapshot limit must be 1..=7500"
        );
        Ok(())
    }
}
