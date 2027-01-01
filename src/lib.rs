//! Deterministic bounded automaton harness (`nomaton`).
//!
//! `nomaton` owns the deterministic state machine, typed JSON Schema wire
//! contracts, reducible control-flow validation, verification logic, and
//! compiled `PreToolUse` write-boundary hook behind a pure JSON effect protocol
//! consumed by a thin host runner.
//!
//! Internal modules remain crate-private so `dead_code = "deny"` enforces that
//! no unused production code accumulates behind `pub mod` exports.

mod cli;
mod engine;
mod graph;
mod hooks;
mod ipc;
mod model;
mod policy;
mod presets;
mod schema;
mod storage;
mod verify;

use std::process::ExitCode;

/// Runs the `nomaton` CLI entrypoint.
pub fn run() -> ExitCode {
    cli::run()
}
