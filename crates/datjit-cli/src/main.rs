use std::io::{self, Write};
use std::process::ExitCode;

use clap::{Parser, Subcommand};

mod commands;
mod corpus_dir;
mod error;
mod output;

#[derive(Parser)]
#[command(
    name = "datjit",
    version,
    about = "Synthetic data generation from DDL schemas"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Generate synthetic data from a DDL schema
    Generate(Box<commands::generate::GenerateArgs>),
    /// Parse and statically validate a DDL schema without generating data
    Validate(commands::validate::ValidateArgs),
    /// Inspect a DDL schema: print parsed summary, dependency graph, and volume plan
    Inspect(commands::inspect::InspectArgs),
    /// Schema introspection: export, diff, and dependency graph
    Schema(commands::schema::SchemaArgs),
    /// Manage and inspect corpus data sources
    Corpus(commands::corpus::CorpusArgs),
    /// Run the offline Model Context Protocol (MCP) server over stdio
    Mcp,
    /// Start an interactive or scripted datjit REPL
    Repl(commands::repl::ReplArgs),
    /// Print the datjit version and exit
    Version,
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(err) => err.exit(),
    };

    let result = match cli.command {
        Commands::Generate(args) => commands::generate::run(*args),
        Commands::Validate(args) => commands::validate::run(args),
        Commands::Inspect(args) => commands::inspect::run(args),
        Commands::Schema(args) => commands::schema::run(args),
        Commands::Corpus(args) => commands::corpus::run(args),
        Commands::Mcp => commands::mcp::run(),
        Commands::Repl(args) => commands::repl::run(args),
        Commands::Version => commands::version::run(),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(exit) => {
            let _ = writeln!(io::stderr(), "Error: {exit}");
            ExitCode::from(exit.exit_code() as u8)
        }
    }
}
