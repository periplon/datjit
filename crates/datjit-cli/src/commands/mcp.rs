use std::io;

use datjit::DatjitService;
use datjit_mcp::{serve, McpOptions};

use crate::error::CliResult;

pub fn run() -> CliResult {
    let svc = DatjitService::new_default();
    let stdin = io::stdin();
    let stdout = io::stdout();
    let opts = McpOptions {
        version: env!("CARGO_PKG_VERSION").to_string(),
    };
    match serve(stdin.lock(), stdout.lock(), &svc, opts) {
        // The client closed its end: a normal shutdown.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => Ok(other?),
    }
}
