//! fillbias recorder: Binance spot diff-depth + trade streams, verbatim, to hourly
//! zstd files. See `session` for the stream rules and `writer` for durability.

mod capcheck;
mod clockprobe;
mod config;
mod session;
mod snapshot;
mod stamp;
mod writer;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result};
use clap::Parser;
use fillbias_core::capture::FORMAT_VERSION;
use fillbias_core::time::Utc;
use serde_json::json;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

use config::{Cli, Cmd, RecordArgs};
use session::Ctx;
use stamp::Stamper;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Record(mut args) => {
            args.validate()?;
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(record(args))
        }
        Cmd::Capcheck { paths } => capcheck::run(&paths),
    }
}

async fn record(args: RecordArgs) -> Result<()> {
    let stamper = Arc::new(Stamper::new());
    let run_id = Utc::from_ns(stamper.now().0).second_stamp();
    let root = args.data_dir.join("binance");
    let header = json!({
        "recorder_git_sha": env!("FILLBIAS_GIT_SHA"),
        "format_version": FORMAT_VERSION,
        "stream_url": session::stream_url(&args),
        "args": args,
        "host_os": std::env::consts::OS,
    });
    let wstats = Arc::new(writer::WriterStats::default());
    let (tx, writer_handle) = writer::spawn(
        writer::WriterConfig {
            root: root.clone(),
            run_id: run_id.clone(),
            header,
        },
        stamper.clone(),
        wstats.clone(),
    )
    .context("start writer")?;

    let (sd_tx, sd_rx) = watch::channel(false);
    tokio::spawn(signals(sd_tx));

    let http = reqwest::Client::builder()
        .user_agent(concat!("fillbias-recorder/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let ctx = Ctx {
        args: Arc::new(args),
        tx,
        stamper,
        http,
        shutdown: sd_rx,
        wstats: wstats.clone(),
    };
    ctx.meta(0, json!({"type": "run_start", "run_id": run_id}));
    tracing::info!(%run_id, root = %root.display(), git = env!("FILLBIAS_GIT_SHA"), "recorder starting");

    let probe = tokio::spawn(clockprobe::run(ctx.clone()));
    let sess = tokio::spawn(session::run(ctx.clone()));
    let _ = sess.await;
    let _ = probe.await;

    ctx.meta(0, json!({"type": "shutdown", "clean": true}));
    drop(ctx); // last Sender → writer drains, finishes the zstd frame, fsyncs
    let files = tokio::task::spawn_blocking(move || writer_handle.join())
        .await?
        .map_err(|_| anyhow::anyhow!("writer thread panicked"))?
        .context("writer")?;
    tracing::info!(
        lines = wstats.lines.load(Ordering::Relaxed),
        mb_uncompressed = wstats.bytes_raw.load(Ordering::Relaxed) as f64 / 1e6,
        files = files.len(),
        "clean shutdown; all buffered data written"
    );
    for f in files {
        tracing::info!(path = %f.display(), "closed");
    }
    Ok(())
}

/// First Ctrl-C / SIGTERM: graceful shutdown. Second Ctrl-C: exit immediately.
async fn signals(sd_tx: watch::Sender<bool>) {
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term => {}
    }
    tracing::warn!("shutdown requested: draining and closing files (Ctrl-C again to force)");
    let _ = sd_tx.send(true);
    let _ = tokio::signal::ctrl_c().await;
    tracing::error!("forced exit; the current file is readable up to the last 1 s flush");
    std::process::exit(130);
}
