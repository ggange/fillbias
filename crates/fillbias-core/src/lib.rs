//! fillbias-core: pure, I/O-free building blocks shared by the recorder and replay.
//!
//! Nothing in here touches the network or an async runtime, so every piece can be
//! unit-tested with hand-written inputs and replayed deterministically.
//!
//! Data path: `capture` (raw lines) → `events` (typed) → `feed` (book sync +
//! exchange-time ordering) → `sim` (one shared `book`, N × [`strategy::Run`], each with
//! a `fill` model and `accounting`).

pub mod accounting;
pub mod binance;
pub mod book;
pub mod capture;
pub mod events;
pub mod feed;
pub mod fill;
pub mod fixed;
pub mod sim;
pub mod strategy;
pub mod sync;
pub mod synth;
pub mod time;
