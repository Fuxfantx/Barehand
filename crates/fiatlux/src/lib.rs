//! Fiatlux, Barehand's opt-in local inference engine. Discovery does not load weights.

pub mod catalog;
mod format;

/// Product name shared by the engine and its host.
pub const NAME: &str = "Fiatlux";
