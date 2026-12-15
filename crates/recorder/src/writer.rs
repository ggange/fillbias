//! The writer thread: the only code that touches capture files.
//!
//! Design:
//! - Runs on a plain OS thread, not on the async runtime, because zstd compression and
//!   file I/O are blocking work. Producers (async tasks) send over an *unbounded*
//!   `std::sync::mpsc` channel, so sending never blocks or awaits; at ~30 KB/s the
//!   queue only grows if the disk stalls. A bounded channel would either stall the
//!   WebSocket reader (and Binance drops slow readers) or drop data. Instead, senders
//!   count `queued` and the writer counts `lines`; the session's stats log prints the
//!   difference as `writer_backlog`.
//! - Assigns `seq` in the order records are written, so `seq` is strictly increasing
//!   within a run and a missing number means a lost line.
//! - Rotates on the UTC hour of each record's `recv_ns`, never backwards (a record
//!   stamped just before the hour that arrives just after goes into the new file).
//! - Flushes a zstd block every second: a crash loses at most ~1 s, and the files on
//!   disk are always readable up to the last flush (see core `capture` tests).
//! - On shutdown (all senders dropped) it drains the queue, finishes the zstd frame
//!   and fsyncs. File names include the run id, so a restart never overwrites.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fillbias_core::capture::{FILE_EXT, FORMAT_VERSION, Kind, Record};
use fillbias_core::time::{Utc, hour_floor_ns};
use serde_json::json;

use crate::stamp::Stamper;

const FLUSH_EVERY: Duration = Duration::from_secs(1);
const ZSTD_LEVEL: i32 = 3;

/// A record before the writer assigns its `seq`.
#[derive(Debug)]
pub struct Pending {
    pub recv_ns: i64,
    pub mono_ns: u64,
    pub conn: u32,
    pub kind: Kind,
    pub payload: String,
}

#[derive(Debug, Default)]
pub struct WriterStats {
    /// Records handed to the channel (incremented by senders).
    pub queued: AtomicU64,
    /// Records written (incremented by the writer thread).
    pub lines: AtomicU64,
    pub bytes_raw: AtomicU64,
    pub files: AtomicU64,
}

impl WriterStats {
    /// Records sent but not yet written: the channel's depth, give or take one in flight.
    pub fn backlog(&self) -> u64 {
        let written = self.lines.load(Ordering::Relaxed);
        self.queued.load(Ordering::Relaxed).saturating_sub(written)
    }
}

pub struct WriterConfig {
    pub root: PathBuf,
    pub run_id: String,
    /// Run-level metadata repeated in every file header.
    pub header: serde_json::Value,
}

struct OpenFile {
    path: PathBuf,
    hour_ns: i64,
    enc: zstd::stream::write::Encoder<'static, BufWriter<File>>,
}

impl OpenFile {
    fn create(root: &Path, run_id: &str, hour_ns: i64) -> io::Result<Self> {
        let t = Utc::from_ns(hour_ns);
        let dir = root.join(t.date());
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}_{run_id}.{FILE_EXT}", t.hour_stamp()));
        // create_new: refuse to clobber an existing file.
        let f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let enc = zstd::stream::write::Encoder::new(BufWriter::new(f), ZSTD_LEVEL)?;
        Ok(OpenFile { path, hour_ns, enc })
    }

    fn close(self) -> io::Result<PathBuf> {
        let buf = self.enc.finish()?;
        let f = buf.into_inner().map_err(|e| e.into_error())?;
        f.sync_all()?;
        Ok(self.path)
    }
}

/// Joins to the list of files closed during the run.
pub type WriterHandle = JoinHandle<io::Result<Vec<PathBuf>>>;

pub fn spawn(
    cfg: WriterConfig,
    stamper: Arc<Stamper>,
    stats: Arc<WriterStats>,
) -> io::Result<(mpsc::Sender<Pending>, WriterHandle)> {
    fs::create_dir_all(&cfg.root)?;
    let (tx, rx) = mpsc::channel::<Pending>();
    let handle = std::thread::Builder::new()
        .name("capture-writer".into())
        .spawn(move || run(cfg, rx, stamper, stats))?;
    Ok((tx, handle))
}

fn run(
    cfg: WriterConfig,
    rx: mpsc::Receiver<Pending>,
    stamper: Arc<Stamper>,
    stats: Arc<WriterStats>,
) -> io::Result<Vec<PathBuf>> {
    let mut seq: u64 = 0;
    let mut cur: Option<OpenFile> = None;
    let mut closed = Vec::new();
    let mut line = Vec::with_capacity(64 * 1024);
    let mut last_flush = Instant::now();

    let mut write = |f: &mut OpenFile, p: Pending, seq: &mut u64| -> io::Result<()> {
        line.clear();
        Record {
            recv_ns: p.recv_ns,
            mono_ns: p.mono_ns,
            seq: *seq,
            conn: p.conn,
            kind: p.kind,
            payload: p.payload,
        }
        .encode_into(&mut line);
        *seq += 1;
        f.enc.write_all(&line)?;
        stats.lines.fetch_add(1, Ordering::Relaxed);
        stats
            .bytes_raw
            .fetch_add(line.len() as u64, Ordering::Relaxed);
        Ok(())
    };

    loop {
        let wait = FLUSH_EVERY.saturating_sub(last_flush.elapsed());
        match rx.recv_timeout(wait) {
            Ok(p) => {
                let hour = hour_floor_ns(p.recv_ns);
                let need_new = match &cur {
                    None => true,
                    Some(f) => hour > f.hour_ns,
                };
                if need_new {
                    let prev = cur.take().map(OpenFile::close).transpose()?;
                    let mut f = OpenFile::create(&cfg.root, &cfg.run_id, hour)?;
                    stats.files.fetch_add(1, Ordering::Relaxed);
                    tracing::info!(path = %f.path.display(), "opened capture file");
                    let (recv_ns, mono_ns) = stamper.now();
                    let header = json!({
                        "type": "file_header",
                        "format_version": FORMAT_VERSION,
                        "run_id": cfg.run_id,
                        "hour_utc": Utc::from_ns(hour).hour_stamp(),
                        "prev_file": prev.as_ref().map(|p| p.display().to_string()),
                        "run": cfg.header,
                    });
                    let h = Pending {
                        recv_ns,
                        mono_ns,
                        conn: 0,
                        kind: Kind::Meta,
                        payload: header.to_string(),
                    };
                    write(&mut f, h, &mut seq)?;
                    if let Some(p) = prev {
                        tracing::info!(path = %p.display(), "closed capture file");
                        closed.push(p);
                    }
                    cur = Some(f);
                }
                let f = cur.as_mut().expect("file open");
                write(f, p, &mut seq)?;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if last_flush.elapsed() >= FLUSH_EVERY {
            if let Some(f) = cur.as_mut() {
                f.enc.flush()?;
            }
            last_flush = Instant::now();
        }
    }
    if let Some(f) = cur.take() {
        let p = f.close()?;
        tracing::info!(path = %p.display(), "closed capture file (shutdown)");
        closed.push(p);
    }
    Ok(closed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fillbias_core::capture::CaptureReader;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "fillbias-test-{name}-{}-{}",
            std::process::id(),
            Stamper::new().now().0
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    const H: i64 = 3_600_000_000_000;

    #[test]
    fn backlog_is_queued_minus_written() {
        let s = WriterStats::default();
        s.queued.store(10, Ordering::Relaxed);
        s.lines.store(7, Ordering::Relaxed);
        assert_eq!(s.backlog(), 3);
        // The writer can momentarily be ahead of a sender's increment: never negative.
        s.lines.store(11, Ordering::Relaxed);
        assert_eq!(s.backlog(), 0);
    }

    #[test]
    fn rotates_hourly_and_roundtrips() {
        let root = tmpdir("rotate");
        let stats = Arc::new(WriterStats::default());
        let cfg = WriterConfig {
            root: root.clone(),
            run_id: "test".into(),
            header: json!({"k": 1}),
        };
        let (tx, h) = spawn(cfg, Arc::new(Stamper::new()), stats.clone()).unwrap();
        let t0 = 1_797_328_800_000_000_000; // 2026-12-15T10:00Z
        // Third record is stamped in hour 10 but arrives after hour 11 opened.
        let stamps = [t0 + 1, t0 + H, t0 + H - 1, t0 + 2 * H + 5];
        for (i, &ns) in stamps.iter().enumerate() {
            tx.send(Pending {
                recv_ns: ns,
                mono_ns: i as u64,
                conn: 1,
                kind: Kind::Ws,
                payload: format!("{{\"i\":{i}}}"),
            })
            .unwrap();
        }
        drop(tx);
        let files = h.join().unwrap().unwrap();
        assert_eq!(files.len(), 3);
        assert!(files[0].ends_with("2026-12-15/20261215T10Z_test.fbcap.zst"));

        let mut all = Vec::new();
        for f in &files {
            let mut rd = CaptureReader::open(f).unwrap();
            let recs: Vec<_> = rd.by_ref().map(Result::unwrap).collect();
            assert!(rd.truncated().is_none());
            assert!(recs[0].payload.contains("\"file_header\""));
            all.extend(recs.into_iter().filter(|r| r.kind == Kind::Ws));
        }
        // Late arrival went to the open 11:00 file (no going back); nothing lost.
        let ids: Vec<_> = all.iter().map(|r| r.mono_ns).collect();
        assert_eq!(ids, vec![0, 1, 2, 3]);
        let seqs: Vec<_> = all.iter().map(|r| r.seq).collect();
        assert!(seqs.windows(2).all(|w| w[0] < w[1]));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn never_overwrites_existing_file() {
        let root = tmpdir("clobber");
        let t0 = 1_797_328_800_000_000_000;
        let first = OpenFile::create(&root, "same", t0).unwrap();
        first.close().unwrap();
        assert!(OpenFile::create(&root, "same", t0).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
