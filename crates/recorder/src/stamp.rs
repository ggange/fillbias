//! Receive timestamps.
//!
//! Every record carries two clocks, read together:
//! - wall clock (`SystemTime`, ns since the Unix epoch): comparable with Binance's
//!   `E`/`T` fields, but can step if NTP corrects the system clock;
//! - monotonic (`Instant` since recorder start): never steps, so intervals and
//!   ordering stay trustworthy even if the wall clock jumps.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug)]
pub struct Stamper {
    start: Instant,
}

impl Stamper {
    pub fn new() -> Self {
        Stamper {
            start: Instant::now(),
        }
    }

    /// `(wall_ns_since_epoch, mono_ns_since_start)`.
    pub fn now(&self) -> (i64, u64) {
        let mono = self.start.elapsed().as_nanos() as u64;
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock after 1970")
            .as_nanos() as i64;
        (wall, mono)
    }
}
