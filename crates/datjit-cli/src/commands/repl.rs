use std::io::{self, IsTerminal};
use std::path::PathBuf;

use clap::Args;
use datjit::DatjitService;
use datjit_repl::Session;

use crate::error::CliResult;

#[derive(Args)]
pub struct ReplArgs {
    /// Optional DDL schema file to preload before entering the REPL
    pub schema: Option<PathBuf>,
}

pub fn run(args: ReplArgs) -> CliResult {
    let svc = DatjitService::new_default();
    let mut sess = Session::new(svc);

    if let Some(ref path) = args.schema {
        let mut out_err = io::stderr();
        let mut err_err = io::stderr();
        sess.preload_schema(path, &mut out_err, &mut err_err);
    }

    let stdin = io::stdin();
    if stdin.is_terminal() {
        sess.run_interactive()?;
    } else {
        let stdout = io::stdout();
        let stderr = io::stderr();
        sess.run_scripted(stdin.lock(), &mut stdout.lock(), &mut stderr.lock())?;
    }

    Ok(())
}
