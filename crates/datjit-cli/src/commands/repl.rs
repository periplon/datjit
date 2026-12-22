use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::sync::Arc;

use clap::Args;
use datjit::DatjitService;
use datjit_repl::Session;

use crate::corpus_dir::{existing_corpus_dir, overlay_problems};
use crate::error::{CliExit, CliResult};
use crate::output::{self, StderrWarningSink};

#[derive(Args)]
pub struct ReplArgs {
    /// Optional DDL schema file to preload before entering the REPL
    pub schema: Option<PathBuf>,

    /// Read custom corpus overlay files from this directory (default: $DATJIT_CORPUS_DIR,
    /// else what `corpus update` installed)
    #[arg(long)]
    pub corpus_dir: Option<PathBuf>,
}

pub fn run(args: ReplArgs) -> CliResult {
    let mut builder = DatjitService::builder().with_warning_sink(Arc::new(StderrWarningSink));
    if let Some(dir) = existing_corpus_dir(args.corpus_dir)? {
        for problem in overlay_problems(&dir)? {
            output::warn(&problem);
        }
        builder = builder.with_overlay_dir(dir);
    }
    let mut sess = Session::new(builder.build()?);

    if let Some(ref path) = args.schema {
        let mut out_err = io::stderr();
        let mut err_err = io::stderr();
        sess.preload_schema(path, &mut out_err, &mut err_err);
    }

    let stdin = io::stdin();
    if stdin.is_terminal() {
        sess.run_interactive()?;
    } else {
        sess.run_scripted(stdin.lock(), &mut output::stdout(), &mut io::stderr())?;
        if sess.had_errors() {
            return Err(CliExit::runtime("one or more REPL commands failed"));
        }
    }

    Ok(())
}
