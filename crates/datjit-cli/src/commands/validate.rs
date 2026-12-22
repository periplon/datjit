use std::fs;
use std::io::Write;
use std::path::PathBuf;

use clap::Args;
use datjit::DatjitService;

use crate::corpus_dir::{existing_corpus_dir, overlay_problems};
use crate::error::{CliExit, CliResult};
use crate::output;

#[derive(Args)]
pub struct ValidateArgs {
    /// Path to DDL schema file
    pub schema: PathBuf,

    /// Read custom corpus overlay files from this directory (default: $DATJIT_CORPUS_DIR,
    /// else what `corpus update` installed)
    #[arg(long)]
    pub corpus_dir: Option<PathBuf>,
}

pub fn run(args: ValidateArgs) -> CliResult {
    let input = fs::read_to_string(&args.schema)
        .map_err(|e| CliExit::runtime(format!("open {}: {e}", args.schema.display())))?;

    let corpus_dir = existing_corpus_dir(args.corpus_dir)?;
    let svc = match &corpus_dir {
        Some(dir) => DatjitService::builder().with_overlay_dir(dir).build()?,
        None => DatjitService::new_default(),
    };
    let doc = svc.parse(&input)?;
    svc.validate(&doc)?;
    if let Some(dir) = &corpus_dir {
        let problems = overlay_problems(dir)?;
        if !problems.is_empty() {
            return Err(CliExit::runtime(problems.join("\n")));
        }
    }
    for warning in svc.lint(&doc) {
        output::warn(&warning);
    }
    writeln!(output::stdout(), "OK")?;
    Ok(())
}
