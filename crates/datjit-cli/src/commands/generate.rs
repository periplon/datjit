use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Args;

use datjit_core::plan::collect_refs;
use datjit_core::ports::{DataGenerator, DdlParser, GenerateOptions, OutputWriter};
use datjit_corpus::CorpusRegistry;
use datjit_generator::GenerationEngine;
use datjit_output::{CsvWriter, JsonWriter, NdJsonWriter, SqlDialect, SqlWriter, YamlWriter};
use datjit_parser::YamlParser;

#[derive(Args)]
pub struct GenerateArgs {
    /// Path to DDL schema file
    pub schema: PathBuf,

    /// Output file or directory (default: stdout)
    #[arg(short, long)]
    pub output: Option<PathBuf>,

    /// Output format: json, csv, ndjson, yaml, sql
    #[arg(short, long, default_value = "json")]
    pub format: String,

    /// Override seed for deterministic generation
    #[arg(long)]
    pub seed: Option<u64>,

    /// Override locale
    #[arg(long)]
    pub locale: Option<String>,

    /// Pretty-print output
    #[arg(long)]
    pub pretty: bool,

    /// Override volume per entity (comma-separated, e.g. "User=100,Order=500")
    #[arg(long)]
    pub volume: Option<String>,

    /// Generate only this entity (full dependency graph generated for determinism)
    #[arg(long)]
    pub entity: Option<String>,

    /// SQL dialect: postgres, mysql, sqlite
    #[arg(long, default_value = "postgres")]
    pub sql_dialect: String,

    /// Show generation plan without generating data
    #[arg(long)]
    pub dry_run: bool,
}

pub fn run(args: GenerateArgs) -> Result<()> {
    let input = fs::read_to_string(&args.schema)
        .with_context(|| format!("Failed to read schema: {}", args.schema.display()))?;

    let parser = YamlParser;
    let doc = parser
        .parse(&input)
        .with_context(|| "Failed to parse DDL schema")?;

    let mut opts = GenerateOptions {
        seed: args.seed,
        locale: args.locale.clone(),
        entity_filter: args.entity.clone(),
        ..Default::default()
    };

    // Parse --volume overrides into GenerateOptions (never mutating `doc`)
    if let Some(volume_str) = &args.volume {
        for pair in volume_str.split(',') {
            let pair = pair.trim();
            if let Some((entity, count_str)) = pair.split_once('=') {
                let entity = entity.trim();
                let count: usize = count_str
                    .trim()
                    .parse()
                    .with_context(|| format!("Invalid volume count for '{entity}': {count_str}"))?;
                opts.volumes.insert(entity.to_string(), count);
            } else {
                anyhow::bail!("Invalid --volume format: '{pair}'. Expected Entity=N");
            }
        }
    }

    if let Some(target_entity) = &args.entity {
        if !doc.entities.contains_key(target_entity.as_str()) {
            anyhow::bail!("Entity '{}' not found in schema", target_entity);
        }
    }

    // Handle --dry-run
    if args.dry_run {
        eprintln!("Dry run - generation plan:");
        eprintln!("  Domain: {}", doc.domain);

        let visible_entities: Vec<&String> = if let Some(target) = &args.entity {
            let deps = collect_entity_deps(&doc, target);
            doc.entities
                .keys()
                .filter(|k| deps.contains(k.as_str()))
                .collect()
        } else {
            doc.entities.keys().collect()
        };

        eprintln!("  Entities ({})", visible_entities.len());

        for name in visible_entities {
            let entity = &doc.entities[name];
            let vol = if let Some(v) = opts.volumes.get(name) {
                format!("{v}")
            } else {
                doc.volume
                    .get(name)
                    .map(|v| match v {
                        datjit_core::model::VolumeSpec::Exact(n) => format!("{n}"),
                        datjit_core::model::VolumeSpec::Range(lo, hi) => format!("{lo}..{hi}"),
                        datjit_core::model::VolumeSpec::Inferred => "~inferred".into(),
                    })
                    .unwrap_or_else(|| "100 (default)".into())
            };

            let deps: Vec<String> = collect_refs(&entity.fields)
                .into_iter()
                .filter(|t| t != "self" && t != name)
                .collect();

            let dep_str = if deps.is_empty() {
                String::new()
            } else {
                format!(" -> depends on: {}", deps.join(", "))
            };

            eprintln!(
                "    {name}: {} fields, volume={vol}{dep_str}",
                entity.fields.len()
            );
        }

        if !doc.rules.is_empty() {
            eprintln!("  Rules: {}", doc.rules.len());
        }
        return Ok(());
    }

    let effective_locale = args
        .locale
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let gl = doc.generation.locale.as_str();
            if !gl.is_empty() && gl != "en-US" {
                Some(gl)
            } else {
                None
            }
        })
        .or_else(|| (!doc.locale.is_empty()).then_some(doc.locale.as_str()))
        .unwrap_or("en-US");

    let corpus = Arc::new(CorpusRegistry::new(effective_locale));
    let engine = GenerationEngine::new(corpus);

    let dataset = engine
        .generate_with_options(&doc, &opts)
        .with_context(|| "Failed to generate data")?;

    // Select writer based on format
    let sql_dialect = args
        .sql_dialect
        .parse::<SqlDialect>()
        .unwrap_or(SqlDialect::Postgres);

    let writer: Box<dyn OutputWriter> = match args.format.to_lowercase().as_str() {
        "json" => Box::new(JsonWriter::new(args.pretty || args.output.is_none())),
        "csv" => Box::new(CsvWriter::new()),
        "ndjson" | "jsonl" => Box::new(NdJsonWriter::new()),
        "yaml" | "yml" => Box::new(YamlWriter::new()),
        "sql" => Box::new(SqlWriter::new(sql_dialect)),
        other => {
            anyhow::bail!("Unsupported format: {other}. Supported: json, csv, ndjson, yaml, sql");
        }
    };

    // Write output
    match args.output {
        Some(path) => {
            let mut file = fs::File::create(&path)
                .with_context(|| format!("Failed to create output file: {}", path.display()))?;
            writer
                .write(&dataset, &mut file)
                .with_context(|| "Failed to write output")?;
            eprintln!(
                "Generated {} total rows across {} entities -> {}",
                dataset.total_rows(),
                dataset.entities.len(),
                path.display()
            );
        }
        None => {
            let stdout = io::stdout();
            let mut handle = stdout.lock();
            writer
                .write(&dataset, &mut handle)
                .with_context(|| "Failed to write to stdout")?;
        }
    }

    Ok(())
}

/// Collect an entity and all its transitive dependencies (including compound/polymorphic refs).
fn collect_entity_deps(
    doc: &datjit_core::model::DdlDocument,
    entity_name: &str,
) -> std::collections::HashSet<String> {
    let mut deps = std::collections::HashSet::new();
    let mut queue = vec![entity_name.to_string()];

    while let Some(name) = queue.pop() {
        if !deps.insert(name.clone()) {
            continue;
        }
        if let Some(entity) = doc.entities.get(&name) {
            for target in collect_refs(&entity.fields) {
                if target != "self" && target != name {
                    queue.push(target);
                }
            }
        }
    }

    deps
}
