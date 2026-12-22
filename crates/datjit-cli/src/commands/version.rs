use std::io::Write;

use crate::error::CliResult;
use crate::output;

pub fn run() -> CliResult {
    writeln!(output::stdout(), "datjit v{}", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}
