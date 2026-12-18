use std::fs;
use std::path::PathBuf;

use clap::Args;
use datjit::DatjitService;

use crate::error::{CliExit, CliResult};

#[derive(Args)]
pub struct ValidateArgs {
    /// Path to DDL schema file
    pub schema: PathBuf,

    /// Read custom corpus overlay files from this directory
    #[arg(long)]
    pub corpus_dir: Option<PathBuf>,
}

pub fn run(args: ValidateArgs) -> CliResult {
    let input = fs::read_to_string(&args.schema)
        .map_err(|e| CliExit::runtime(format!("open {}: {e}", args.schema.display())))?;

    let svc = match args.corpus_dir {
        Some(dir) => DatjitService::builder().with_overlay_dir(dir).build()?,
        None => DatjitService::new_default(),
    };
    let doc = svc.parse(&input)?;
    svc.validate(&doc)?;
    println!("OK");
    Ok(())
}
