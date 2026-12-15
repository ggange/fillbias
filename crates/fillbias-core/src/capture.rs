//! The raw capture format: hourly zstd files of tab-separated text lines.
//!
//! ```text
//! recv_ns \t mono_ns \t seq \t conn \t kind \t payload \n
//! ```
//!
//! - `recv_ns`: local receive time, ns since the Unix epoch, from the system clock,
//!   stamped as soon as the frame is handed to us by the WebSocket library.
//! - `mono_ns`: monotonic ns since recorder start (reveals wall-clock steps).
//! - `seq`: per-run line counter assigned by the writer, so lost lines are detectable.
//! - `conn`: WebSocket connection number within the run (0 for non-WS records).
//! - `kind`: `W` WebSocket text frame (verbatim); `S` REST depth snapshot as
//!   `<SYMBOL> <verbatim body>` (the body itself does not name the symbol), written at
//!   the point the live sync consumed it; `M` meta JSON written by the recorder; `X` a payload that contained
//!   a newline and was therefore stored JSON-string-escaped (never expected).
//!
//! Why text and not a binary format: `zstdcat file | head` shows you the data, Python
//! can read it with no custom parser, and the payload stays byte-for-byte what
//! Binance sent. The overhead of the five header fields is small after compression.
//!
//! Files are concatenations of zstd frames/blocks; the writer flushes a block every
//! second, so a crash leaves a readable prefix. The reader treats a corrupt or
//! truncated tail as the end of the file and reports it via [`CaptureReader::truncated`].

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

use thiserror::Error;

/// Bumped if the line layout ever changes; recorded in each file header.
pub const FORMAT_VERSION: u32 = 1;
pub const FILE_EXT: &str = "fbcap.zst";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Ws,
    Snapshot,
    Meta,
    Escaped,
}

impl Kind {
    pub fn as_char(self) -> char {
        match self {
            Kind::Ws => 'W',
            Kind::Snapshot => 'S',
            Kind::Meta => 'M',
            Kind::Escaped => 'X',
        }
    }
    fn from_str(s: &str) -> Option<Self> {
        Some(match s {
            "W" => Kind::Ws,
            "S" => Kind::Snapshot,
            "M" => Kind::Meta,
            "X" => Kind::Escaped,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub recv_ns: i64,
    pub mono_ns: u64,
    pub seq: u64,
    pub conn: u32,
    pub kind: Kind,
    pub payload: String,
}

/// All capture files under the given files/directories, in chronological order.
/// Names are `<YYYYMMDDTHHZ>_<run id>.fbcap.zst`, so sorting by file name is
/// chronological (by hour, then by run start within an hour).
pub fn collect_files(paths: &[std::path::PathBuf]) -> io::Result<Vec<std::path::PathBuf>> {
    fn walk(p: &Path, out: &mut Vec<std::path::PathBuf>) -> io::Result<()> {
        if p.is_dir() {
            for e in std::fs::read_dir(p)? {
                walk(&e?.path(), out)?;
            }
        } else if p.to_string_lossy().ends_with(FILE_EXT) {
            out.push(p.to_owned());
        }
        Ok(())
    }
    let mut out = Vec::new();
    for p in paths {
        walk(p, &mut out)?;
    }
    out.sort_by_key(|p| p.file_name().map(|n| n.to_owned()));
    Ok(out)
}

/// Split an `S` payload into `(symbol, verbatim REST body)`.
pub fn split_snapshot_payload(payload: &str) -> Option<(&str, &str)> {
    payload.split_once(' ')
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("malformed line {line}: {reason}")]
    Malformed { line: u64, reason: &'static str },
}

impl Record {
    /// Append this record as one line to `out`. A payload containing `\n` is stored
    /// JSON-escaped with kind `X`, so a line is always exactly one record.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        use std::io::Write;
        let (kind, payload) = if self.payload.contains('\n') {
            (
                Kind::Escaped,
                serde_json::to_string(&self.payload).expect("string serializes"),
            )
        } else {
            (self.kind, self.payload.clone())
        };
        // Writing to a Vec cannot fail.
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}",
            self.recv_ns,
            self.mono_ns,
            self.seq,
            self.conn,
            kind.as_char(),
            payload
        );
    }

    /// Parse one line (without its trailing `\n`). `X` records are unescaped and
    /// returned with kind `Escaped` so callers can still see that it happened.
    pub fn decode(line: &str, line_no: u64) -> Result<Record, CaptureError> {
        let bad = |reason| CaptureError::Malformed {
            line: line_no,
            reason,
        };
        let mut it = line.splitn(6, '\t');
        let mut next = |r| it.next().ok_or_else(|| bad(r));
        let recv_ns = next("recv_ns")?.parse().map_err(|_| bad("recv_ns"))?;
        let mono_ns = next("mono_ns")?.parse().map_err(|_| bad("mono_ns"))?;
        let seq = next("seq")?.parse().map_err(|_| bad("seq"))?;
        let conn = next("conn")?.parse().map_err(|_| bad("conn"))?;
        let kind = Kind::from_str(next("kind")?).ok_or_else(|| bad("kind"))?;
        let raw = next("payload")?;
        let payload = if kind == Kind::Escaped {
            serde_json::from_str(raw).map_err(|_| bad("escaped payload"))?
        } else {
            raw.to_owned()
        };
        Ok(Record {
            recv_ns,
            mono_ns,
            seq,
            conn,
            kind,
            payload,
        })
    }
}

/// Streaming reader over one capture file.
pub struct CaptureReader<R: Read> {
    inner: BufReader<R>,
    buf: String,
    line_no: u64,
    truncated: Option<String>,
    done: bool,
}

impl CaptureReader<zstd::stream::read::Decoder<'static, BufReader<File>>> {
    pub fn open(path: &Path) -> io::Result<Self> {
        let dec = zstd::stream::read::Decoder::new(File::open(path)?)?;
        Ok(Self::new(dec))
    }
}

impl<R: Read> CaptureReader<R> {
    pub fn new(decompressed: R) -> Self {
        CaptureReader {
            inner: BufReader::new(decompressed),
            buf: String::new(),
            line_no: 0,
            truncated: None,
            done: false,
        }
    }

    /// `Some(reason)` if the file ended in a corrupt/truncated block or a partial line.
    pub fn truncated(&self) -> Option<&str> {
        self.truncated.as_deref()
    }
}

impl<R: Read> Iterator for CaptureReader<R> {
    type Item = Result<Record, CaptureError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        self.buf.clear();
        match self.inner.read_line(&mut self.buf) {
            Ok(0) => {
                self.done = true;
                None
            }
            Ok(_) if !self.buf.ends_with('\n') => {
                self.done = true;
                self.truncated = Some(format!("partial last line ({} bytes)", self.buf.len()));
                None
            }
            Ok(_) => {
                self.line_no += 1;
                let line = &self.buf[..self.buf.len() - 1];
                Some(Record::decode(line, self.line_no))
            }
            Err(e) => {
                // A crash mid-block shows up as a zstd/io error at the tail.
                self.done = true;
                self.truncated = Some(format!("read error after line {}: {e}", self.line_no));
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn rec(seq: u64, kind: Kind, payload: &str) -> Record {
        Record {
            recv_ns: 1_797_330_264_914_424_123,
            mono_ns: 42,
            seq,
            conn: 1,
            kind,
            payload: payload.into(),
        }
    }

    #[test]
    fn line_roundtrip_keeps_payload_verbatim() {
        // Tabs inside the payload are fine: it is the last field.
        let r = rec(7, Kind::Ws, "{\"a\":\"x\ty\"}");
        let mut out = Vec::new();
        r.encode_into(&mut out);
        let s = String::from_utf8(out).unwrap();
        assert!(s.ends_with('\n'));
        assert_eq!(Record::decode(s.trim_end_matches('\n'), 1).unwrap(), r);
    }

    #[test]
    fn newline_payload_is_escaped_not_split() {
        let r = rec(1, Kind::Ws, "line1\nline2");
        let mut out = Vec::new();
        r.encode_into(&mut out);
        assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 1);
        let d = Record::decode(std::str::from_utf8(&out).unwrap().trim_end(), 1).unwrap();
        assert_eq!(d.kind, Kind::Escaped);
        assert_eq!(d.payload, "line1\nline2");
    }

    fn compress(records: &[Record], flush_after_each: bool) -> Vec<u8> {
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
        for r in records {
            let mut line = Vec::new();
            r.encode_into(&mut line);
            enc.write_all(&line).unwrap();
            if flush_after_each {
                enc.flush().unwrap();
            }
        }
        enc.finish().unwrap()
    }

    #[test]
    fn reads_complete_file() {
        let rs: Vec<_> = (0..100).map(|i| rec(i, Kind::Meta, "{}")).collect();
        let bytes = compress(&rs, false);
        let mut rd = CaptureReader::new(zstd::stream::read::Decoder::new(&bytes[..]).unwrap());
        let got: Vec<_> = rd.by_ref().map(Result::unwrap).collect();
        assert_eq!(got, rs);
        assert!(rd.truncated().is_none());
    }

    #[test]
    fn truncated_tail_yields_flushed_prefix() {
        // Simulates kill -9: the frame was never finished, the last block is cut.
        let rs: Vec<_> = (0..50).map(|i| rec(i, Kind::Ws, "{\"x\":1}")).collect();
        let full = compress(&rs, true);
        let cut = &full[..full.len() - 7];
        let mut rd = CaptureReader::new(zstd::stream::read::Decoder::new(cut).unwrap());
        let got: Vec<_> = rd.by_ref().map(Result::unwrap).collect();
        assert!(got.len() >= 45, "lost too much: {}", got.len());
        assert_eq!(got[..], rs[..got.len()]);
        assert!(rd.truncated().is_some());
    }
}
