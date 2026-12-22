use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use clap::Args;

use datjit::{DatjitService, VolumeSpec, DEFAULT_ENTITY_VOLUME};

use crate::error::{CliExit, CliResult};
use crate::output;

#[derive(Args)]
pub struct InspectArgs {
    /// Path to DDL schema file
    pub schema: PathBuf,

    /// Infer and display CRUD tools, triggers, and MCP tool definitions
    #[arg(long)]
    pub infer_tools: bool,
}

pub fn run(args: InspectArgs) -> CliResult {
    let input = fs::read_to_string(&args.schema)
        .map_err(|e| CliExit::runtime(format!("open {}: {e}", args.schema.display())))?;

    let svc = DatjitService::new_default();
    let doc = svc.parse(&input)?;
    let graph = svc.dependency_graph(&doc);
    let summary = svc.schema_summary(&doc);

    let mut out = output::stdout();
    writeln!(out, "Schema Summary")?;
    writeln!(out, "==============")?;
    writeln!(out, "Domain: {}", doc.domain)?;
    if let Some(version) = &doc.version {
        writeln!(out, "Version: {version}")?;
    }
    writeln!(out, "Locale: {}", doc.locale)?;
    if let Some(seed) = doc.seed {
        writeln!(out, "Seed: {seed}")?;
    }
    writeln!(out)?;

    // Entities with rich field, decorator, and metadata details
    writeln!(out, "Entities ({}):", doc.entities.len())?;
    for ((name, entity), rendered) in doc.entities.iter().zip(&summary.entities) {
        let vol = doc
            .volume
            .get(name)
            .map(format_volume_short)
            .unwrap_or_else(|| format!("{DEFAULT_ENTITY_VOLUME} (default)"));

        writeln!(
            out,
            "  {name}: {} fields, volume={vol}",
            entity.fields.len()
        )?;

        for ((field_name, field), rendered) in entity.fields.iter().zip(&rendered.fields) {
            let signature = std::iter::once(&rendered.field_type)
                .chain(&rendered.decorators)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            let meta = match (&field.label, &field.description) {
                (Some(l), Some(d)) => format!("  — \"{l}\": {d}"),
                (Some(l), None) => format!("  — \"{l}\""),
                (None, Some(d)) => format!("  — {d}"),
                (None, None) => String::new(),
            };
            writeln!(out, "    {field_name}: {signature}{meta}")?;
        }
    }
    writeln!(out)?;

    // Dependency graph
    writeln!(out, "Dependency Graph:")?;
    let mut deps: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in graph.edges.iter().filter(|e| e.from != e.to) {
        deps.entry(&edge.from).or_default().push(&edge.to);
    }
    for name in doc.entities.keys() {
        match deps.get(name.as_str()) {
            Some(targets) => writeln!(out, "  {name} -> {}", targets.join(", "))?,
            None => writeln!(out, "  {name} (no dependencies)")?,
        }
    }
    writeln!(out)?;

    // Volume plan
    writeln!(out, "Volume Plan:")?;
    for name in doc.entities.keys() {
        let vol = doc
            .volume
            .get(name)
            .map(format_volume_rows)
            .unwrap_or_else(|| format!("{DEFAULT_ENTITY_VOLUME} rows (default)"));
        writeln!(out, "  {name}: {vol}")?;
    }

    if !doc.enums.is_empty() {
        writeln!(out)?;
        writeln!(out, "Enums ({}):", doc.enums.len())?;
        for (name, enum_def) in &doc.enums {
            let has_descriptions = enum_def.variants.iter().any(|v| v.description.is_some());
            if has_descriptions {
                writeln!(out, "  {name}: {} variants", enum_def.variants.len())?;
                for v in &enum_def.variants {
                    if let Some(desc) = &v.description {
                        let label = v
                            .label
                            .as_deref()
                            .map(|l| format!(" ({l})"))
                            .unwrap_or_default();
                        writeln!(out, "    - {}{label}: {desc}", v.value)?;
                    } else {
                        writeln!(out, "    - {}", v.value)?;
                    }
                }
            } else {
                writeln!(out, "  {name}: {} variants", enum_def.variants.len())?;
            }
        }
    }

    if !doc.rules.is_empty() {
        writeln!(out)?;
        writeln!(out, "Rules ({}):", doc.rules.len())?;
        for (i, rule) in summary.rules.iter().enumerate() {
            writeln!(out, "  [{}] {rule}", i + 1)?;
        }
    }

    if args.infer_tools {
        writeln!(out)?;
        writeln!(out, "Inferred Tools")?;
        writeln!(out, "==============")?;
        for tools in svc.infer_tools(&doc) {
            writeln!(out)?;
            writeln!(out, "  {}:", tools.entity_name)?;

            if let Some(list) = &tools.list {
                match list.max_page_size {
                    Some(max) => writeln!(
                        out,
                        "    LIST (page_size={}, max_page_size={max})",
                        list.page_size
                    )?,
                    None => writeln!(out, "    LIST (page_size={})", list.page_size)?,
                }
                if !list.filters.is_empty() {
                    writeln!(out, "      filters: {}", list.filters.join(", "))?;
                }
                if !list.sorts.is_empty() {
                    writeln!(out, "      sorts: {}", list.sorts.join(", "))?;
                }
                if !list.search_fields.is_empty() {
                    writeln!(out, "      search: {}", list.search_fields.join(", "))?;
                }
            }

            if let Some(get) = &tools.get {
                writeln!(out, "    GET (by {})", get.primary_key)?;
            }

            if let Some(create) = &tools.create {
                writeln!(out, "    CREATE")?;
                if !create.required_fields.is_empty() {
                    writeln!(out, "      required: {}", create.required_fields.join(", "))?;
                }
                if !create.optional_fields.is_empty() {
                    writeln!(out, "      optional: {}", create.optional_fields.join(", "))?;
                }
                if !create.defaults.is_empty() {
                    let defaults: Vec<String> = create
                        .defaults
                        .iter()
                        .map(|(field, value)| format!("{field}={value}"))
                        .collect();
                    writeln!(out, "      defaults: {}", defaults.join(", "))?;
                }
            }

            if let Some(update) = &tools.update {
                writeln!(out, "    UPDATE")?;
                if !update.mutable_fields.is_empty() {
                    writeln!(out, "      mutable: {}", update.mutable_fields.join(", "))?;
                }
            }

            if let Some(delete) = &tools.delete {
                writeln!(out, "    DELETE ({})", delete.strategy)?;
            }

            if !tools.relationships.is_empty() {
                let names: Vec<&str> = tools
                    .relationships
                    .iter()
                    .map(|r| r.name.as_str())
                    .collect();
                writeln!(out, "    RELATIONSHIPS: {}", names.join(", "))?;
            }

            if !tools.triggers.is_empty() {
                writeln!(out, "    TRIGGERS:")?;
                for trig in &tools.triggers {
                    let on = trig.on_fields.join(", ");
                    if !trig.recomputed_fields.is_empty() {
                        writeln!(
                            out,
                            "      on({on}) -> recompute: {}",
                            trig.recomputed_fields.join(", ")
                        )?;
                    }
                    if !trig.validated_rules.is_empty() {
                        writeln!(
                            out,
                            "      on({on}) -> validate: {}",
                            trig.validated_rules.join(", ")
                        )?;
                    }
                }
            }
        }

        if !doc.mcp_tools.is_empty() {
            writeln!(out)?;
            writeln!(out, "MCP Tools ({}):", doc.mcp_tools.len())?;
            for (name, tool) in &doc.mcp_tools {
                writeln!(out, "  {name} ({:?})", tool.kind)?;
                writeln!(out, "    {}", tool.description)?;
                if !tool.input.is_empty() {
                    let params: Vec<String> = tool
                        .input
                        .iter()
                        .map(|(k, v)| format!("{k}: {v}"))
                        .collect();
                    writeln!(out, "    input: {}", params.join(", "))?;
                }
                if !tool.output.is_empty() {
                    let params: Vec<String> = tool
                        .output
                        .iter()
                        .map(|(k, v)| format!("{k}: {v}"))
                        .collect();
                    writeln!(out, "    output: {}", params.join(", "))?;
                }
            }
        }
    }

    Ok(())
}

fn format_volume_short(v: &VolumeSpec) -> String {
    match v {
        VolumeSpec::Exact(n) => format!("{n}"),
        VolumeSpec::Range(lo, hi) => format!("{lo}..{hi}"),
        VolumeSpec::Inferred => "~inferred".into(),
    }
}

fn format_volume_rows(v: &VolumeSpec) -> String {
    match v {
        VolumeSpec::Exact(n) => format!("{n} rows"),
        VolumeSpec::Range(lo, hi) => format!("{lo}..{hi} rows"),
        VolumeSpec::Inferred => "~inferred".into(),
    }
}
