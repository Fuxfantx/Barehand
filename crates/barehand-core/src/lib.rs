//! Barehand's pure domain model.
//!
//! Nothing in this crate opens a window, touches the network or starts a process. It owns the
//! shapes the rest of the program agrees on: where data lives, what settings mean, the editable
//! transcript, session records, the shell-interpreter registry and the model catalogue.

pub mod base64;
pub mod cancel;
pub mod config;
pub mod digest;
pub mod error;
pub mod journal;
pub mod models;
mod o200k;
pub mod paths;
pub mod prompt;
pub mod script;
pub mod session;
pub mod time;
pub mod transcript;

pub use cancel::CancelToken;
pub use error::{Error, Result};
