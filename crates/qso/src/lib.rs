//! Reads FT8/FT4 messages and decides what to send next. No radio, audio or
//! clock is used here, so whole contacts can be tested instantly.

mod engine;
mod grid;
mod message;

pub use engine::{Engine, Event, Finished, Heard, MAX_SIGNALS, Signal, Status, Working, is_standard};
pub use grid::{describe_path, path};
pub use message::{Filter, Parsed, Payload, base_call, is_to, parse};
