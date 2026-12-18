//! Offline-only built-in MCP tools: `generate`, `validate`, `inspect`, and `sample`.

use std::str::FromStr;

use datjit::{
    planned_total_rows, value_to_json, GenerateOptions, GenerationProfile, IndexMap, Runtime,
    SqlDialect, SqlIndexMode, ValueRequest, WriteOptions,
};
use serde_json::{json, Map, Value};

use crate::tool::{McpTool, ToolContext, ToolError};

/// Maximum accepted YAML schema byte length (512 KiB).
pub const MAX_SCHEMA_BYTES: usize = 512 * 1024;
/// Maximum total generated rows allowed in a single `generate` call.
pub const MAX_TOTAL_ROWS: usize = 100_000;
/// Maximum number of values a single `sample` call may return.
pub const MAX_SAMPLE_COUNT: usize = 100;
/// Default number of values returned by `sample` when `count` is omitted.
pub const DEFAULT_SAMPLE_COUNT: usize = 5;

fn read_string<'a>(
    args: &'a Map<String, Value>,
    key: &str,
    required: bool,
    cap_bytes: Option<usize>,
) -> Result<Option<&'a str>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => {
            if required {
                Err(ToolError::new(format!("missing required \"{key}\"")))
            } else {
                Ok(None)
            }
        }
        Some(Value::String(s)) => {
            if let Some(cap) = cap_bytes {
                if s.len() > cap {
                    return Err(ToolError::new(format!("\"{key}\" exceeds {cap} bytes")));
                }
            }
            if required && s.is_empty() {
                return Err(ToolError::new(format!("missing required \"{key}\"")));
            }
            Ok(Some(s.as_str()))
        }
        Some(_) => Err(ToolError::new(format!("\"{key}\" must be a string"))),
    }
}

fn read_i64(args: &Map<String, Value>, key: &str) -> Result<Option<i64>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| ToolError::new(format!("\"{key}\" must be an integer"))),
        Some(_) => Err(ToolError::new(format!("\"{key}\" must be an integer"))),
    }
}

fn read_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(ToolError::new(format!("\"{key}\" must be a boolean"))),
    }
}

fn read_f64(args: &Map<String, Value>, key: &str) -> Result<Option<f64>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|v| v.is_finite())
            .map(Some)
            .ok_or_else(|| ToolError::new(format!("\"{key}\" must be a finite number"))),
        Some(_) => Err(ToolError::new(format!("\"{key}\" must be a number"))),
    }
}

fn read_volumes(args: &Map<String, Value>) -> Result<IndexMap<String, usize>, ToolError> {
    let mut out = IndexMap::new();
    let Some(raw) = args.get("volumes") else {
        return Ok(out);
    };
    if raw.is_null() {
        return Ok(out);
    }
    let Some(obj) = raw.as_object() else {
        return Err(ToolError::new("\"volumes\" must be an object"));
    };
    for (entity, val) in obj {
        let Some(num) = val.as_number() else {
            return Err(ToolError::new(format!(
                "volume for \"{entity}\" must be an integer"
            )));
        };
        if let Some(i) = num.as_i64() {
            if i < 0 {
                return Err(ToolError::new(format!(
                    "volume for \"{entity}\" must not be negative"
                )));
            }
            let count = usize::try_from(i).unwrap_or(usize::MAX);
            out.insert(entity.clone(), count);
        } else if let Some(u) = num.as_u64() {
            let count = usize::try_from(u).unwrap_or(usize::MAX);
            out.insert(entity.clone(), count);
        } else {
            return Err(ToolError::new(format!(
                "volume for \"{entity}\" must be an integer"
            )));
        }
    }
    Ok(out)
}

/// Offline `generate` tool: parses, validates, generates, and serializes a DDL schema.
pub struct GenerateTool;

impl McpTool for GenerateTool {
    fn name(&self) -> &'static str {
        "generate"
    }

    fn description(&self) -> &'static str {
        "Generate a deterministic synthetic dataset from a datjit DDL schema. \
         The schema is a YAML string. Output is one text block in the chosen format. \
         Generation is offline and seeded: pass seed to vary the output (default 0). \
         Minimal schema example:\n\
         domain: demo\n\
         entities:\n\
           User:\n\
             id: uuid @primary\n\
             name: person.full\n\
             email: email"
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "schema": {
                    "type": "string",
                    "description": "datjit DDL schema (YAML string, max 512 KiB)"
                },
                "format": {
                    "type": "string",
                    "enum": ["json", "csv", "ndjson", "yaml", "sql"],
                    "description": "output format (default json)"
                },
                "seed": {
                    "type": "integer",
                    "description": "generation seed; same seed yields byte-identical output (default 0)"
                },
                "entity": {
                    "type": "string",
                    "description": "emit only rows for this entity"
                },
                "volumes": {
                    "type": "object",
                    "description": "per-entity row count overrides (entity name -> non-negative integer)",
                    "additionalProperties": { "type": "integer", "minimum": 0 }
                },
                "pretty": {
                    "type": "boolean",
                    "description": "human-friendly output where the format supports it (default false)"
                },
                "sql_dialect": {
                    "type": "string",
                    "enum": ["postgres", "mysql", "sqlite"],
                    "description": "SQL dialect when format is sql (default postgres)"
                },
                "sql_indexes": {
                    "type": "string",
                    "enum": ["manual", "auto", "none"],
                    "description": "SQL index emission mode (default manual)"
                },
                "profile": {
                    "type": "string",
                    "enum": ["realistic", "edge", "hostile"],
                    "description": "generation profile (default realistic)"
                },
                "dirty_rate": {
                    "type": "number",
                    "minimum": 0.0,
                    "maximum": 1.0,
                    "description": "global dirty-data rate in [0.0, 1.0] (default 0.0)"
                }
            },
            "required": ["schema"]
        })
    }

    fn call(&self, ctx: &ToolContext<'_>, args: &Map<String, Value>) -> Result<String, ToolError> {
        let schema = read_string(args, "schema", true, Some(MAX_SCHEMA_BYTES))?
            .ok_or_else(|| ToolError::new("missing required \"schema\""))?;

        let raw_format = read_string(args, "format", false, None)?.unwrap_or("json");
        let format = if raw_format.is_empty() {
            "json"
        } else {
            raw_format
        };
        let canonical_format = ctx.service.resolve_format(format).ok_or_else(|| {
            ToolError::new(format!(
                "unknown format \"{format}\" (available: {})",
                ctx.service.formats().join(", ")
            ))
        })?;

        let entity = read_string(args, "entity", false, None)?
            .filter(|s| !s.is_empty())
            .map(String::from);

        let raw_dialect = read_string(args, "sql_dialect", false, None)?.unwrap_or("postgres");
        let dialect_str = if raw_dialect.is_empty() {
            "postgres"
        } else {
            raw_dialect
        };
        let dialect =
            SqlDialect::from_str(dialect_str).map_err(|e| ToolError::new(e.to_string()))?;

        let raw_indexes = read_string(args, "sql_indexes", false, None)?.unwrap_or("manual");
        let indexes_str = if raw_indexes.is_empty() {
            "manual"
        } else {
            raw_indexes
        };
        let sql_indexes =
            SqlIndexMode::from_str(indexes_str).map_err(|e| ToolError::new(e.to_string()))?;

        let raw_profile = read_string(args, "profile", false, None)?.unwrap_or("realistic");
        let profile_str = if raw_profile.is_empty() {
            "realistic"
        } else {
            raw_profile
        };
        let profile =
            GenerationProfile::from_str(profile_str).map_err(|e| ToolError::new(e.to_string()))?;

        let dirty_rate = read_f64(args, "dirty_rate")?.unwrap_or(0.0);
        if !(0.0..=1.0).contains(&dirty_rate) {
            return Err(ToolError::new(format!(
                "\"dirty_rate\" must be between 0.0 and 1.0, got {dirty_rate}"
            )));
        }

        let pretty = read_bool(args, "pretty")?.unwrap_or(false);
        let volumes = read_volumes(args)?;

        // Seed defaults to exact 0 (never clock) for deterministic agent retries.
        let seed_i64 = read_i64(args, "seed")?.unwrap_or(0);
        let seed_u64 = seed_i64 as u64;

        let doc = ctx
            .service
            .parse(schema)
            .map_err(|e| ToolError::new(e.to_string()))?;

        if let Some(ref target) = entity {
            if !doc.entities.contains_key(target.as_str()) {
                let avail: Vec<&str> = doc.entities.keys().map(String::as_str).collect();
                return Err(ToolError::new(format!(
                    "unknown entity \"{target}\" (available: {})",
                    avail.join(", ")
                )));
            }
        }

        // Enforce 100k row cap with saturating addition BEFORE generating.
        let planned = planned_total_rows(&doc, &volumes);
        if planned > MAX_TOTAL_ROWS {
            return Err(ToolError::new(format!(
                "requested volume {planned} exceeds cap {MAX_TOTAL_ROWS}"
            )));
        }

        ctx.service
            .validate(&doc)
            .map_err(|e| ToolError::new(e.to_string()))?;

        let gen_opts = GenerateOptions {
            seed: Some(seed_u64),
            locale: None,
            volumes,
            profile,
            dirty_rate: (dirty_rate > 0.0).then_some(dirty_rate),
            dirty_kinds: Vec::new(),
            entity_filter: None,
        };

        let ds = ctx
            .service
            .generate_with_options(&doc, &gen_opts)
            .map_err(|e| ToolError::new(e.to_string()))?;

        let write_opts = WriteOptions {
            sql_dialect: Some(dialect.as_str().to_string()),
            sql_indexes,
            pretty,
            entity_filter: entity,
            standalone_entity: false,
            ..WriteOptions::default()
        };

        let mut buf = Vec::new();
        ctx.service
            .write(&ds, Some(&doc), canonical_format, &mut buf, &write_opts)
            .map_err(|e| ToolError::new(e.to_string()))?;

        String::from_utf8(buf).map_err(|e| ToolError::new(e.to_string()))
    }
}

/// Offline `validate` tool: returns `isError: false` for both valid and invalid schemas.
pub struct ValidateTool;

impl McpTool for ValidateTool {
    fn name(&self) -> &'static str {
        "validate"
    }

    fn description(&self) -> &'static str {
        "Parse and statically validate a datjit DDL schema (YAML string). \
         Returns \"schema is valid (N entities)\" or the parse/validation diagnostic \
         with its location. Invalid schemas return isError:false because the tool \
         answered the validation question."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "schema": {
                    "type": "string",
                    "description": "datjit DDL schema (YAML string, max 512 KiB)"
                }
            },
            "required": ["schema"]
        })
    }

    fn call(&self, ctx: &ToolContext<'_>, args: &Map<String, Value>) -> Result<String, ToolError> {
        let schema = read_string(args, "schema", true, Some(MAX_SCHEMA_BYTES))?
            .ok_or_else(|| ToolError::new("missing required \"schema\""))?;

        let doc = match ctx.service.parse(schema) {
            Ok(d) => d,
            Err(err) => return Ok(err.to_string()),
        };

        if let Err(err) = ctx.service.validate(&doc) {
            return Ok(err.to_string());
        }

        Ok(format!("schema is valid ({} entities)", doc.entities.len()))
    }
}

/// Offline `inspect` tool: parses a schema and returns its pretty JSON [`datjit::Inspection`].
pub struct InspectTool;

impl McpTool for InspectTool {
    fn name(&self) -> &'static str {
        "inspect"
    }

    fn description(&self) -> &'static str {
        "Summarise a datjit DDL schema as pretty JSON: entities, field counts, \
         dependencies, volumes, enums, and rules. No data is generated."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "schema": {
                    "type": "string",
                    "description": "datjit DDL schema (YAML string, max 512 KiB)"
                }
            },
            "required": ["schema"]
        })
    }

    fn call(&self, ctx: &ToolContext<'_>, args: &Map<String, Value>) -> Result<String, ToolError> {
        let schema = read_string(args, "schema", true, Some(MAX_SCHEMA_BYTES))?
            .ok_or_else(|| ToolError::new("missing required \"schema\""))?;

        let doc = ctx
            .service
            .parse(schema)
            .map_err(|e| ToolError::new(e.to_string()))?;

        let inspection = ctx.service.inspect(&doc);
        serde_json::to_string_pretty(&inspection).map_err(|e| ToolError::new(e.to_string()))
    }
}

/// Offline `sample` tool: samples `count` values for one semantic type via [`datjit::DatjitRuntime`].
pub struct SampleTool;

impl McpTool for SampleTool {
    fn name(&self) -> &'static str {
        "sample"
    }

    fn description(&self) -> &'static str {
        "Sample values for a single datjit semantic type (e.g. \"email\", \
         \"person.full\", \"address.city\"). Returns a JSON array. Deterministic: \
         same seed yields the same array; pass seed to vary (default 0)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "semantic": {
                    "type": "string",
                    "description": "semantic type name, e.g. email or person.full"
                },
                "count": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_SAMPLE_COUNT,
                    "description": "number of values to sample (1..100, default 5)"
                },
                "seed": {
                    "type": "integer",
                    "description": "base seed; same seed yields the same array (default 0)"
                }
            },
            "required": ["semantic"]
        })
    }

    fn call(&self, ctx: &ToolContext<'_>, args: &Map<String, Value>) -> Result<String, ToolError> {
        let semantic = read_string(args, "semantic", true, None)?
            .ok_or_else(|| ToolError::new("missing required \"semantic\""))?;

        let count = match read_i64(args, "count")? {
            Some(c) if (1..=(MAX_SAMPLE_COUNT as i64)).contains(&c) => c as usize,
            Some(_) => {
                return Err(ToolError::new(format!(
                    "count must be between 1 and {MAX_SAMPLE_COUNT}"
                )));
            }
            None => DEFAULT_SAMPLE_COUNT,
        };

        let base_seed = read_i64(args, "seed")?.unwrap_or(0);

        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let derived = base_seed.wrapping_add(i as i64) as u64;
            let val = ctx
                .runtime
                .generate_value(&ValueRequest {
                    semantic: Some(semantic.to_string()),
                    seed: Some(derived),
                    ..ValueRequest::default()
                })
                .map_err(|e| ToolError::new(e.to_string()))?;
            out.push(value_to_json(&val));
        }

        serde_json::to_string_pretty(&out).map_err(|e| ToolError::new(e.to_string()))
    }
}
