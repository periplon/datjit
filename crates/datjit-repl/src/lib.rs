//! Interactive and scripted REPL for `datjit`.
//!
//! Decoupled from CLI argument parsing so sessions and tab-completion can be
//! embedded and tested directly.

pub mod commands;
pub mod completer;
pub mod session;
pub mod state;

pub use commands::{DispatchOutcome, COMMAND_NAMES};
pub use completer::CompletionEngine;
pub use session::{history_file_path, Session};
pub use state::SessionState;
