use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use clap::Args;

use datjit::{
    check_volume_overrides, parse_seed_str, planned_entity_rows, DatjitService, GenerationProfile,
    IndexMap, SqlDialect, SqlIndexMode, WriteOptions,
};
use datjit_llm::HttpLlmProvider;

use crate::corpus_dir::existing_corpus_dir;
use crate::error::{CliExit, CliResult};
use crate::output::{self, StderrWarningSink};

#[derive(Args)]
pub struct GenerateArgs {
    /// Path to DDL schema file
    pub schema: PathBuf,

    /// Output file path (default: stdout; '-' also writes to stdout)
    #[arg(short, long)]
    pub output: Option<String>,

    /// Output format: json, csv, ndjson (or jsonl), yaml (or yml), sql
    #[arg(short, long, default_value = "json")]
    pub format: String,

    /// Override seed for deterministic generation (accepts signed or unsigned integers)
    #[arg(long, allow_hyphen_values = true)]
    pub seed: Option<String>,

    /// Override locale (e.g. en-US)
    #[arg(long)]
    pub locale: Option<String>,

    /// Generation profile: realistic, edge, hostile
    #[arg(long, default_value = "realistic")]
    pub profile: String,

    /// Override volume per entity (repeat or comma-separate, e.g. --volume User=10,Order=20)
    #[arg(long, value_delimiter = ',')]
    pub volume: Vec<String>,

    /// Emit only rows for this entity (full dependency graph generated for determinism)
    #[arg(long)]
    pub entity: Option<String>,

    /// SQL dialect: postgres (or pg/postgresql), mysql, sqlite
    #[arg(long, default_value = "postgres")]
    pub sql_dialect: String,

    /// SQL index emission mode: manual, auto, none
    #[arg(long, default_value = "manual")]
    pub sql_indexes: String,

    /// Pretty-print output where supported
    #[arg(long)]
    pub pretty: bool,

    /// Parse and validate only; print generation plan to stdout and exit 0
    #[arg(long)]
    pub dry_run: bool,

    /// Read custom corpus overlay files from this directory (default: $DATJIT_CORPUS_DIR,
    /// else what `corpus update` installed)
    #[arg(long)]
    pub corpus_dir: Option<PathBuf>,

    /// Call configured live LLM provider instead of deterministic offline stubs
    #[arg(long)]
    pub llm_live: bool,

    /// Send live LLM requests to this base URL instead of the schema's, along with the key in
    /// DATJIT_LLM_API_KEY (default: $DATJIT_LLM_ENDPOINT)
    #[arg(long, value_name = "URL", requires = "llm_live")]
    pub llm_endpoint: Option<String>,

    /// Global dirty-data rate in [0.0, 1.0] (0 disables)
    #[arg(long, default_value_t = 0.0)]
    pub dirty_rate: f64,
}

pub fn run(args: GenerateArgs) -> CliResult {
    // Validate CLI flags BEFORE reading/parsing so usage errors exit 2 immediately.
    let profile = GenerationProfile::from_str(&args.profile)
        .map_err(|e| CliExit::usage(format!("invalid --profile: {e}")))?;

    let sql_dialect = SqlDialect::from_str(&args.sql_dialect)
        .map_err(|e| CliExit::usage(format!("invalid --sql-dialect: {e}")))?;

    let sql_indexes = SqlIndexMode::from_str(&args.sql_indexes)
        .map_err(|e| CliExit::usage(format!("invalid --sql-indexes: {e}")))?;

    if !args.dirty_rate.is_finite() || !(0.0..=1.0).contains(&args.dirty_rate) {
        return Err(CliExit::usage(format!(
            "invalid --dirty-rate {} (must be between 0.0 and 1.0)",
            args.dirty_rate
        )));
    }

    let seed = args
        .seed
        .as_deref()
        .map(|s| parse_seed_str(s).map_err(|e| CliExit::usage(format!("invalid --seed: {e}"))))
        .transpose()?;

    let volumes = parse_volume_flags(&args.volume)?;

    let mut builder = DatjitService::builder()
        .with_profile(profile)
        .with_warning_sink(Arc::new(StderrWarningSink));
    if let Some(seed) = seed {
        builder = builder.with_seed(seed);
    }
    if let Some(locale) = args.locale.as_deref().filter(|s| !s.is_empty()) {
        builder = builder.with_locale(locale);
    }
    if !volumes.is_empty() {
        builder = builder.with_volumes(volumes.clone());
    }
    if let Some(dir) = existing_corpus_dir(args.corpus_dir)? {
        builder = builder.with_overlay_dir(dir);
    }
    if args.llm_live {
        let mut provider = HttpLlmProvider::new();
        if let Some((source, url)) = llm_endpoint(args.llm_endpoint) {
            provider = provider
                .with_endpoint(url)
                .map_err(|e| CliExit::usage(format!("{source}: {e}")))?;
        }
        builder = builder.with_llm(Arc::new(provider));
    }
    if args.dirty_rate > 0.0 {
        builder = builder.with_dirty_rate(args.dirty_rate);
    }

    let svc = builder.build()?;

    let canonical_format = svc.resolve_format(&args.format).ok_or_else(|| {
        CliExit::usage(format!(
            "unknown format {:?} (available: {})",
            args.format,
            svc.formats().join(", ")
        ))
    })?;

    let input = fs::read_to_string(&args.schema)
        .map_err(|e| CliExit::runtime(format!("open {}: {e}", args.schema.display())))?;
    let doc = svc.parse(&input)?;

    if let Some(ref target_entity) = args.entity {
        if !doc.entities.contains_key(target_entity.as_str()) {
            let avail: Vec<&str> = doc.entities.keys().map(String::as_str).collect();
            return Err(CliExit::usage(format!(
                "unknown entity {:?} (available: {})",
                target_entity,
                avail.join(", ")
            )));
        }
    }

    check_volume_overrides(&doc, &volumes).map_err(|e| CliExit::usage(e.to_string()))?;

    svc.validate(&doc)?;
    for warning in svc.lint(&doc) {
        output::warn(&warning);
    }

    if args.dry_run {
        let mut handle = output::stdout();
        print_generate_plan(&mut handle, &doc, &volumes)?;
        return Ok(());
    }

    // Generate full dependency graph for determinism; apply entity_filter at write time.
    let dataset = svc.generate(&doc)?;

    let write_opts = WriteOptions {
        sql_dialect: Some(sql_dialect.as_str().to_string()),
        sql_indexes,
        pretty: args.pretty,
        entity_filter: args.entity,
        standalone_entity: false,
        ..WriteOptions::default()
    };

    match args.output.as_deref() {
        None | Some("") | Some("-") => {
            let mut handle = output::stdout();
            svc.write(
                &dataset,
                Some(&doc),
                canonical_format,
                &mut handle,
                &write_opts,
            )?;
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
            let mut file = fs::File::create(&out_path)
                .map_err(|e| CliExit::runtime(format!("create {path}: {e}")))?;
            svc.write(
                &dataset,
                Some(&doc),
                canonical_format,
                &mut file,
                &write_opts,
            )?;
            file.flush()?;
        }
    }

    Ok(())
}

/// Endpoint chosen by the user, and where: `--llm-endpoint`, else a non-empty
/// `DATJIT_LLM_ENDPOINT`.
fn llm_endpoint(flag: Option<String>) -> Option<(&'static str, String)> {
    let from_env = || {
        let url = std::env::var_os("DATJIT_LLM_ENDPOINT")?;
        let url = url.to_string_lossy().into_owned();
        (!url.trim().is_empty()).then_some(("DATJIT_LLM_ENDPOINT", url))
    };
    flag.map(|url| ("--llm-endpoint", url)).or_else(from_env)
}

fn parse_volume_flags(items: &[String]) -> CliResult<IndexMap<String, usize>> {
    let mut out = IndexMap::new();
    for raw in items {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((name, val_str)) = trimmed.split_once('=') else {
            return Err(CliExit::usage(format!(
                "invalid --volume {trimmed:?} (expected Entity=N)"
            )));
        };
        let name = name.trim();
        let val_str = val_str.trim();
        if name.is_empty() || val_str.is_empty() {
            return Err(CliExit::usage(format!(
                "invalid --volume {trimmed:?} (expected Entity=N)"
            )));
        }
        let signed: i64 = val_str
            .parse()
            .map_err(|e| CliExit::usage(format!("invalid --volume {trimmed:?}: {e}")))?;
        if signed < 0 {
            return Err(CliExit::usage(format!(
                "invalid --volume {trimmed:?}: negative count"
            )));
        }
        let count = usize::try_from(signed)
            .map_err(|_| CliExit::usage(format!("invalid --volume {trimmed:?}: count overflow")))?;
        out.insert(name.to_string(), count);
    }
    Ok(out)
}

fn print_generate_plan(
    w: &mut dyn Write,
    doc: &datjit::DdlDocument,
    overrides: &IndexMap<String, usize>,
) -> io::Result<()> {
    let mut rows: Vec<(&str, usize)> = doc
        .entities
        .keys()
        .map(|name| (name.as_str(), planned_entity_rows(name, doc, overrides)))
        .collect();
    rows.sort_by_key(|(name, _)| *name);

    let total_rows: usize = rows
        .iter()
        .fold(0usize, |acc, (_, count)| acc.saturating_add(*count));
    let parts: Vec<String> = rows
        .iter()
        .map(|(name, count)| format!("{name}={count}"))
        .collect();

    writeln!(
        w,
        "plan: {} entities, totals: {} (rows={total_rows})",
        rows.len(),
        parts.join(", ")
    )
}
