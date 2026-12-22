use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};

use datjit::DatjitService;
use datjit_corpus::overlay::{
    default_overlay_dir, default_overlay_sources_from_env, parse_overlay_source,
    update_overlay_sources,
};
use datjit_corpus::updater;

use crate::corpus_dir::{effective_corpus_dir, existing_corpus_dir, overlay_problems};
use crate::error::{CliExit, CliResult};
use crate::output;

#[derive(Args)]
pub struct CorpusArgs {
    #[command(subcommand)]
    pub command: CorpusCommand,
}

#[derive(Subcommand)]
pub enum CorpusCommand {
    /// List embedded/overlay corpus keys and known built-in remote sources
    List {
        /// Read corpus overlay files from this directory (default: $DATJIT_CORPUS_DIR,
        /// else what `corpus update` installed)
        #[arg(long)]
        corpus_dir: Option<PathBuf>,
    },
    /// Show corpus directory status and embedded/overlay key & entry summary
    Info {
        /// Read corpus overlay files from this directory (default: $DATJIT_CORPUS_DIR,
        /// else what `corpus update` installed)
        #[arg(long)]
        corpus_dir: Option<PathBuf>,
    },
    /// Download and install corpus data (built-in sources or custom --source key=url overlays)
    Update {
        /// Write corpus files to this directory (default: $DATJIT_CORPUS_DIR, else the user's
        /// data directory)
        #[arg(long)]
        corpus_dir: Option<PathBuf>,

        /// Download custom overlay JSON source as key=url (repeat or comma-separate)
        #[arg(long, value_delimiter = ',')]
        source: Vec<String>,
    },
}

pub fn run(args: CorpusArgs) -> CliResult {
    match args.command {
        CorpusCommand::List { corpus_dir } => run_list(corpus_dir),
        CorpusCommand::Info { corpus_dir } => run_info(corpus_dir),
        CorpusCommand::Update { corpus_dir, source } => run_update(corpus_dir, source),
    }
}

fn corpus_service(corpus_dir: Option<&PathBuf>) -> CliResult<DatjitService> {
    let mut builder = DatjitService::builder();
    if let Some(dir) = corpus_dir {
        builder = builder.with_overlay_dir(dir);
    }
    Ok(builder.build()?)
}

/// Tell the user how to load the overlay files in `dir`, unless that happens by itself.
fn write_usage_hint(out: &mut dyn Write, dir: &Path) -> io::Result<()> {
    writeln!(out)?;
    if dir == default_overlay_dir() {
        return writeln!(out, "`datjit` uses this data from now on.");
    }
    writeln!(
        out,
        "To use this data, pass --corpus-dir {0:?} or set DATJIT_CORPUS_DIR={0:?}.",
        dir
    )
}

fn run_list(corpus_dir: Option<PathBuf>) -> CliResult {
    let corpus_dir = existing_corpus_dir(corpus_dir)?;
    let mut out = output::stdout();
    let svc = corpus_service(corpus_dir.as_ref())?;
    let keys = svc.corpus_keys();

    writeln!(out, "Corpus Keys ({}):", keys.len())?;
    for key in &keys {
        writeln!(out, "  {key}")?;
    }
    writeln!(out)?;

    let sources = updater::known_sources();
    writeln!(out, "Known Corpus Sources")?;
    writeln!(out, "====================")?;
    writeln!(out)?;

    for source in &sources {
        writeln!(out, "  {} [{}]", source.name, source.category)?;
        writeln!(out, "    {}", source.description)?;
        writeln!(out, "    License: {}", source.license)?;
        writeln!(out, "    URL: {}", source.url)?;
        writeln!(out)?;
    }

    writeln!(out, "{} sources available", sources.len())?;
    Ok(())
}

fn run_info(corpus_dir: Option<PathBuf>) -> CliResult {
    let corpus_dir = effective_corpus_dir(corpus_dir);
    let mut out = output::stdout();
    let svc = corpus_service(Some(&corpus_dir).filter(|dir| dir.is_dir()))?;
    let keys = svc.corpus_keys();
    let mut total_entries = 0usize;
    for key in &keys {
        if let Ok(entries) = svc.corpus().list("en-US", key) {
            total_entries += entries.len();
        }
    }

    if corpus_dir.is_dir() {
        for problem in overlay_problems(&corpus_dir)? {
            output::warn(&problem);
        }
    }

    let status = updater::check_corpus_status_in(corpus_dir)
        .map_err(|e| CliExit::runtime(format!("Failed to check corpus status: {e}")))?;

    writeln!(out, "Corpus Info")?;
    writeln!(out, "===========")?;
    writeln!(out)?;
    writeln!(out, "Directory: {}", status.corpus_dir.display())?;
    writeln!(out, "keys: {}", keys.len())?;
    writeln!(out, "entries: {total_entries}")?;
    writeln!(out)?;

    if status.installed_locales.is_empty() && status.installed_files.is_empty() {
        writeln!(
            out,
            "No external corpus downloads installed (embedded corpus is always active)."
        )?;
        writeln!(
            out,
            "Run `datjit corpus update` to download additional corpus data."
        )?;
    } else {
        if !status.installed_locales.is_empty() {
            writeln!(
                out,
                "Installed locales ({}): {}",
                status.installed_locales.len(),
                status.installed_locales.join(", ")
            )?;
        }

        if !status.installed_files.is_empty() {
            writeln!(out)?;
            writeln!(out, "Installed files ({}):", status.installed_files.len())?;
            for (name, size) in &status.installed_files {
                if *size > 1024 * 1024 {
                    writeln!(out, "  {} ({:.1} MB)", name, *size as f64 / 1024.0 / 1024.0)?;
                } else {
                    writeln!(out, "  {} ({:.1} KB)", name, *size as f64 / 1024.0)?;
                }
            }
        }

        writeln!(out)?;
        if status.total_size_bytes > 1024 * 1024 {
            writeln!(
                out,
                "Total size: {:.1} MB",
                status.total_size_bytes as f64 / 1024.0 / 1024.0
            )?;
        } else {
            writeln!(
                out,
                "Total size: {:.1} KB",
                status.total_size_bytes as f64 / 1024.0
            )?;
        }
    }

    Ok(())
}

fn run_update(corpus_dir: Option<PathBuf>, raw_sources: Vec<String>) -> CliResult {
    let mut out = output::stdout();
    let mut overlay_sources = default_overlay_sources_from_env()?;
    for raw in &raw_sources {
        let parsed = parse_overlay_source(raw).map_err(|e| CliExit::usage(e.to_string()))?;
        overlay_sources.push(parsed);
    }

    if !overlay_sources.is_empty() {
        let target_dir = corpus_dir.unwrap_or_else(default_overlay_dir);
        let updated = update_overlay_sources(&target_dir, &overlay_sources)?;
        writeln!(
            out,
            "updated {} corpus keys in {}: {}",
            updated.len(),
            target_dir.display(),
            updated.join(", ")
        )?;
        write_usage_hint(&mut out, &target_dir)?;
        return Ok(());
    }

    let target_dir = corpus_dir.unwrap_or_else(updater::default_corpus_dir);
    writeln!(out, "Corpus Update")?;
    writeln!(out, "=============")?;
    writeln!(out)?;
    writeln!(out, "Target directory: {}", target_dir.display())?;
    writeln!(out)?;

    let report = updater::update_corpus(&target_dir, &|msg| {
        let _ = writeln!(output::stdout(), "{msg}");
    })?;

    writeln!(out)?;
    writeln!(out, "Summary:")?;
    writeln!(
        out,
        "  {} files updated ({:.1} MB)",
        report.files_updated.len(),
        report.total_size_bytes as f64 / 1024.0 / 1024.0
    )?;

    if !report.files_updated.is_empty() {
        write_usage_hint(&mut out, &target_dir)?;
    }

    if report.files_failed.is_empty() {
        return Ok(());
    }
    let failures: Vec<String> = report
        .files_failed
        .iter()
        .map(|(name, err)| format!("\n  {name}: {err}"))
        .collect();
    Err(CliExit::runtime(format!(
        "{} corpus sources failed:{}",
        failures.len(),
        failures.concat()
    )))
}
