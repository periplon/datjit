use std::path::PathBuf;

use clap::{Args, Subcommand};

use datjit::DatjitService;
use datjit_corpus::overlay::{
    default_overlay_dir, default_overlay_sources_from_env, parse_overlay_source,
    update_overlay_sources,
};
use datjit_corpus::updater;

use crate::error::{CliExit, CliResult};

#[derive(Args)]
pub struct CorpusArgs {
    #[command(subcommand)]
    pub command: CorpusCommand,
}

#[derive(Subcommand)]
pub enum CorpusCommand {
    /// List embedded/overlay corpus keys and known built-in remote sources
    List {
        /// Read corpus overlay files from this directory
        #[arg(long)]
        corpus_dir: Option<PathBuf>,
    },
    /// Show corpus directory status and embedded/overlay key & entry summary
    Info {
        /// Read corpus overlay files from this directory
        #[arg(long)]
        corpus_dir: Option<PathBuf>,
    },
    /// Download and install corpus data (built-in sources or custom --source key=url overlays)
    Update {
        /// Write corpus files to this directory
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

fn run_list(corpus_dir: Option<PathBuf>) -> CliResult {
    let svc = corpus_service(corpus_dir.as_ref())?;
    let keys = svc.corpus_keys();

    println!("Corpus Keys ({}):", keys.len());
    for key in &keys {
        println!("  {key}");
    }
    println!();

    let sources = updater::known_sources();
    println!("Known Corpus Sources");
    println!("====================");
    println!();

    for source in &sources {
        println!("  {} [{}]", source.name, source.category);
        println!("    {}", source.description);
        println!("    License: {}", source.license);
        println!("    URL: {}", source.url);
        println!();
    }

    println!("{} sources available", sources.len());
    Ok(())
}

fn run_info(corpus_dir: Option<PathBuf>) -> CliResult {
    let svc = corpus_service(corpus_dir.as_ref())?;
    let keys = svc.corpus_keys();
    let mut total_entries = 0usize;
    for key in &keys {
        if let Ok(entries) = svc.corpus().list("en-US", key) {
            total_entries += entries.len();
        }
    }

    let status = match corpus_dir {
        Some(dir) => updater::check_corpus_status_in(dir),
        None => updater::check_corpus_status(),
    }
    .map_err(|e| CliExit::runtime(format!("Failed to check corpus status: {e}")))?;

    println!("Corpus Info");
    println!("===========");
    println!();
    println!("Directory: {}", status.corpus_dir.display());
    println!("keys: {}", keys.len());
    println!("entries: {total_entries}");
    println!();

    if status.installed_locales.is_empty() && status.installed_files.is_empty() {
        println!("No external corpus downloads installed (embedded corpus is always active).");
        println!("Run `datjit corpus update` to download additional corpus data.");
    } else {
        if !status.installed_locales.is_empty() {
            println!(
                "Installed locales ({}): {}",
                status.installed_locales.len(),
                status.installed_locales.join(", ")
            );
        }

        if !status.installed_files.is_empty() {
            println!();
            println!("Installed files ({}):", status.installed_files.len());
            for (name, size) in &status.installed_files {
                if *size > 1024 * 1024 {
                    println!("  {} ({:.1} MB)", name, *size as f64 / 1024.0 / 1024.0);
                } else {
                    println!("  {} ({:.1} KB)", name, *size as f64 / 1024.0);
                }
            }
        }

        println!();
        if status.total_size_bytes > 1024 * 1024 {
            println!(
                "Total size: {:.1} MB",
                status.total_size_bytes as f64 / 1024.0 / 1024.0
            );
        } else {
            println!(
                "Total size: {:.1} KB",
                status.total_size_bytes as f64 / 1024.0
            );
        }
    }

    Ok(())
}

fn run_update(corpus_dir: Option<PathBuf>, raw_sources: Vec<String>) -> CliResult {
    let mut overlay_sources = default_overlay_sources_from_env()?;
    for raw in &raw_sources {
        let parsed = parse_overlay_source(raw).map_err(|e| CliExit::usage(e.to_string()))?;
        overlay_sources.push(parsed);
    }

    if !overlay_sources.is_empty() {
        let target_dir = corpus_dir.unwrap_or_else(default_overlay_dir);
        let updated = update_overlay_sources(&target_dir, &overlay_sources)?;
        println!(
            "updated {} corpus keys in {}: {}",
            updated.len(),
            target_dir.display(),
            updated.join(", ")
        );
        return Ok(());
    }

    let target_dir = corpus_dir.unwrap_or_else(updater::default_corpus_dir);
    println!("Corpus Update");
    println!("=============");
    println!();
    println!("Target directory: {}", target_dir.display());
    println!();

    let report = updater::update_corpus(&target_dir, &|msg| {
        println!("{msg}");
    })?;

    println!();
    println!("Summary:");
    println!(
        "  {} files updated ({:.1} MB)",
        report.files_updated.len(),
        report.total_size_bytes as f64 / 1024.0 / 1024.0
    );

    if !report.files_failed.is_empty() {
        println!("  {} sources failed:", report.files_failed.len());
        for (name, err) in &report.files_failed {
            println!("    {name}: {err}");
        }
    }

    Ok(())
}
