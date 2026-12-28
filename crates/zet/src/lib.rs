//! The `zet` library: the composition root of the workspace.
//!
//! `mode` decides what a given argv means (CLI, window, usage) and
//! `window` runs the terminal window. The binary in `main.rs` is the
//! only other entry point.

pub mod evidence_refs;
pub mod mode;
pub mod terminal_engine;
pub mod window;

#[cfg(feature = "ghostty-vt")]
pub mod ghostty;
