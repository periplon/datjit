use std::fs;
use std::path::PathBuf;

use clap::Args;
use datjit::DatjitService;

use crate::error::{CliExit, CliResult};

#[derive(Args)]
pub struct ValidateArgs {
    /// Path to DDL schema file
    pub schema: PathBuf,
}

pub fn run(args: ValidateArgs) -> CliResult {
    let input = fs::read_to_string(&args.schema)
        .map_err(|e| CliExit::runtime(format!("open {}: {e}", args.schema.display())))?;

    let svc = DatjitService::new_default();
    let doc = svc.parse(&input)?;
    svc.validate(&doc)?;
    println!("OK");
    Ok(())
}
