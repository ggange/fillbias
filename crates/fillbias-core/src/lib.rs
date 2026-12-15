//! fillbias-core: pure, I/O-free building blocks shared by the recorder and replay.
//!
//! Nothing in here touches the network or an async runtime, so every piece can be
//! unit-tested with hand-written inputs and replayed deterministically.

pub mod binance;
pub mod book;
pub mod capture;
pub mod events;
pub mod fixed;
pub mod sync;
pub mod time;
