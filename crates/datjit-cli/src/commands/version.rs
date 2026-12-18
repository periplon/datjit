use crate::error::CliResult;

pub fn run() -> CliResult {
    println!("datjit v{}", env!("CARGO_PKG_VERSION"));
    Ok(())
}
