use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

use clap::{Args, Subcommand};
use datjit::{
    diff_schema_summaries, format_deps_dot, format_deps_mermaid, format_deps_text,
    format_diff_text, load_schema_summary, schema_diff_to_json, schema_summary_to_json,
    schema_summary_to_yaml, DatjitService,
};

use crate::error::{CliExit, CliResult};

#[derive(Args)]
pub struct SchemaArgs {
    #[command(subcommand)]
    pub command: SchemaCommand,
}

#[derive(Subcommand)]
pub enum SchemaCommand {
    /// Export a machine-readable schema summary signature (json|yaml)
    Export(SchemaExportArgs),
    /// Diff two schemas or exported JSON summaries
    Diff(SchemaDiffArgs),
    /// Print the entity dependency graph (text|dot|mermaid)
    Deps(SchemaDepsArgs),
}

#[derive(Args)]
pub struct SchemaExportArgs {
    /// Path to DDL schema file
    pub schema: PathBuf,

    /// Output path (default: stdout; '-' also writes to stdout)
    #[arg(short, long)]
    pub output: Option<String>,

    /// Output format: json or yaml
    #[arg(long, default_value = "json")]
    pub format: String,
}

#[derive(Args)]
pub struct SchemaDiffArgs {
    /// Previous schema YAML or exported JSON summary
    pub old: PathBuf,

    /// Next schema YAML or exported JSON summary
    pub new: PathBuf,

    /// Output format: text or json
    #[arg(long, default_value = "text")]
    pub format: String,

    /// Exit 1 when breaking changes are detected (after printing diff)
    #[arg(long)]
    pub strict: bool,
}

#[derive(Args)]
pub struct SchemaDepsArgs {
    /// Path to DDL schema file
    pub schema: PathBuf,

    /// Output format: text, dot, or mermaid
    #[arg(long, default_value = "text")]
    pub format: String,
}

pub fn run(args: SchemaArgs) -> CliResult {
    match args.command {
        SchemaCommand::Export(a) => run_export(a),
        SchemaCommand::Diff(a) => run_diff(a),
        SchemaCommand::Deps(a) => run_deps(a),
    }
}

fn run_export(args: SchemaExportArgs) -> CliResult {
    let fmt = args.format.to_ascii_lowercase();
    if fmt != "json" && fmt != "yaml" && fmt != "yml" {
        return Err(CliExit::usage(format!(
            "unknown --format {:?} (want json|yaml)",
            args.format
        )));
    }

    let svc = DatjitService::new_default();
    let raw = fs::read_to_string(&args.schema)
        .map_err(|e| CliExit::runtime(format!("open {}: {e}", args.schema.display())))?;
    let doc = svc.parse(&raw)?;
    let summary = svc.schema_summary(&doc);

    let encoded = if fmt == "json" {
        schema_summary_to_json(&summary)?
    } else {
        schema_summary_to_yaml(&summary)?
    };

    match args.output.as_deref() {
        None | Some("") | Some("-") => {
            let stdout = io::stdout();
            let mut handle = stdout.lock();
            handle.write_all(encoded.as_bytes())?;
            handle.flush()?;
        }
        Some(path) => {
            let out_path = PathBuf::from(path);
            if let Some(parent) = out_path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent).map_err(|e| {
                        CliExit::runtime(format!("create dir {}: {e}", parent.display()))
                    })?;
                }
            }
            fs::write(&out_path, encoded.as_bytes())
                .map_err(|e| CliExit::runtime(format!("write {path}: {e}")))?;
        }
    }
    Ok(())
}

fn run_diff(args: SchemaDiffArgs) -> CliResult {
    let fmt = args.format.to_ascii_lowercase();
    if fmt != "text" && fmt != "json" {
        return Err(CliExit::usage(format!(
            "unknown --format {:?} (want text|json)",
            args.format
        )));
    }

    let svc = DatjitService::new_default();
    let old_sum = load_schema_summary(&svc, &args.old)?;
    let new_sum = load_schema_summary(&svc, &args.new)?;
    let diff = diff_schema_summaries(&old_sum, &new_sum);

    let rendered = if fmt == "json" {
        schema_diff_to_json(&diff)?
    } else {
        format_diff_text(&diff)
    };

    let stdout = io::stdout();
    let mut handle = stdout.lock();
    handle.write_all(rendered.as_bytes())?;
    handle.flush()?;

    if args.strict && diff.is_breaking() {
        return Err(CliExit::runtime("breaking changes detected"));
    }
    Ok(())
}

fn run_deps(args: SchemaDepsArgs) -> CliResult {
    let fmt = args.format.to_ascii_lowercase();
    if fmt != "text" && fmt != "dot" && fmt != "mermaid" {
        return Err(CliExit::usage(format!(
            "unknown --format {:?} (want text|dot|mermaid)",
            args.format
        )));
    }

    let svc = DatjitService::new_default();
    let raw = fs::read_to_string(&args.schema)
        .map_err(|e| CliExit::runtime(format!("open {}: {e}", args.schema.display())))?;
    let doc = svc.parse(&raw)?;
    let graph = svc.dependency_graph(&doc);

    let rendered = match fmt.as_str() {
        "dot" => format_deps_dot(&graph),
        "mermaid" => format_deps_mermaid(&graph),
        _ => format_deps_text(&graph),
    };

    let stdout = io::stdout();
    let mut handle = stdout.lock();
    handle.write_all(rendered.as_bytes())?;
    handle.flush()?;
    Ok(())
}
