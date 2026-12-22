//! One-call convenience helpers over [`DatjitService::new_default`] and
//! deterministic JSON/YAML schema summary codecs.

use std::fs;
use std::path::Path;

use indexmap::IndexMap;

use datjit_core::error::DatjitError;
use datjit_core::introspect::{SchemaDiff, SchemaSummary};
use datjit_core::model::DdlDocument;
use datjit_core::ports::{GenerateOptions, GeneratedDataSet, OutputWriter, WriteOptions};
use datjit_core::value::Value;
use datjit_output::encode::JsonValueRef;
use datjit_output::JsonWriter;
use datjit_parser::check_yaml;

use crate::service::DatjitService;

/// Parse, validate, and generate a dataset from an in-memory YAML schema string.
pub fn generate_string(
    schema: &str,
    opts: &GenerateOptions,
) -> Result<(GeneratedDataSet, DdlDocument), DatjitError> {
    let svc = DatjitService::new_default();
    let doc = svc.parse(schema)?;
    svc.validate(&doc)?;
    let ds = svc.generate_with_options(&doc, opts)?;
    Ok((ds, doc))
}

/// Read, parse, validate, and generate a dataset from a schema file on disk.
pub fn generate_file(
    path: impl AsRef<Path>,
    opts: &GenerateOptions,
) -> Result<(GeneratedDataSet, DdlDocument), DatjitError> {
    let raw = fs::read_to_string(path.as_ref())?;
    generate_string(&raw, opts)
}

/// Parse, validate, generate, and extract rows for a single entity from an in-memory schema.
pub fn generate_rows_string(
    schema: &str,
    entity: &str,
    opts: &GenerateOptions,
) -> Result<Vec<IndexMap<String, Value>>, DatjitError> {
    let (ds, _) = generate_string(schema, opts)?;
    ds.entities
        .get(entity)
        .map(|e| e.rows.clone())
        .ok_or_else(|| DatjitError::UnknownEntity(entity.to_string()))
}

/// Read, parse, validate, generate, and extract rows for a single entity from a schema file.
pub fn generate_rows_file(
    path: impl AsRef<Path>,
    entity: &str,
    opts: &GenerateOptions,
) -> Result<Vec<IndexMap<String, Value>>, DatjitError> {
    let raw = fs::read_to_string(path.as_ref())?;
    generate_rows_string(&raw, entity, opts)
}

/// Parse, validate, generate, and serialize a dataset to deterministic pretty JSON.
///
/// # Example
///
/// ```
/// use datjit::{generate_json_string, GenerateOptions};
///
/// let schema = r#"
/// domain: quickstart
/// volume:
///   User: 2
/// entities:
///   User:
///     id: uuid @primary
///     name: person.full
/// "#;
///
/// let opts = GenerateOptions { seed: Some(42), ..Default::default() };
/// let json1 = generate_json_string(schema, &opts).unwrap();
/// let json2 = generate_json_string(schema, &opts).unwrap();
/// assert_eq!(json1, json2);
/// assert!(json1.contains("\"User\""));
/// ```
pub fn generate_json_string(schema: &str, opts: &GenerateOptions) -> Result<String, DatjitError> {
    let (ds, doc) = generate_string(schema, opts)?;
    dataset_to_json(&ds, Some(&doc), true)
}

/// Read, parse, validate, generate, and serialize a schema file to deterministic pretty JSON.
pub fn generate_json_file(
    path: impl AsRef<Path>,
    opts: &GenerateOptions,
) -> Result<String, DatjitError> {
    let raw = fs::read_to_string(path.as_ref())?;
    generate_json_string(&raw, opts)
}

/// Parse, validate, generate, and write deterministic pretty JSON from an in-memory
/// YAML `schema` string to `path`, creating parent directories as needed.
pub fn write_json_file(
    path: impl AsRef<Path>,
    schema: &str,
    opts: &GenerateOptions,
) -> Result<(), DatjitError> {
    let json = generate_json_string(schema, opts)?;
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(path, json.as_bytes())?;
    Ok(())
}

/// Read `schema_path`, generate a dataset, and write it to `output_path` in `format`.
pub fn write_file(
    output_path: impl AsRef<Path>,
    schema_path: impl AsRef<Path>,
    format: &str,
    opts: &GenerateOptions,
    write_opts: &WriteOptions,
) -> Result<(), DatjitError> {
    let svc = DatjitService::new_default();
    let canonical_format = svc.resolve_format(format).ok_or_else(|| {
        DatjitError::validation(format!(
            "unknown format {format:?} (available: {})",
            svc.formats().join(", ")
        ))
    })?;
    let raw = fs::read_to_string(schema_path.as_ref())?;
    let doc = svc.parse(&raw)?;
    svc.validate(&doc)?;
    let ds = svc.generate_with_options(&doc, opts)?;
    if let Some(parent) = output_path.as_ref().parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut file = fs::File::create(output_path.as_ref())?;
    svc.write(&ds, Some(&doc), canonical_format, &mut file, write_opts)
}

/// Parse and statically validate an in-memory YAML schema string.
pub fn validate_string(schema: &str) -> Result<DdlDocument, DatjitError> {
    let svc = DatjitService::new_default();
    let doc = svc.parse(schema)?;
    svc.validate(&doc)?;
    Ok(doc)
}

/// Read, parse, and statically validate a YAML schema file on disk.
pub fn validate_file(path: impl AsRef<Path>) -> Result<DdlDocument, DatjitError> {
    let raw = fs::read_to_string(path.as_ref())?;
    validate_string(&raw)
}

/// Serialize a [`GeneratedDataSet`] into deterministic JSON text (pretty or compact).
pub fn dataset_to_json(
    ds: &GeneratedDataSet,
    doc: Option<&DdlDocument>,
    pretty: bool,
) -> Result<String, DatjitError> {
    let writer = JsonWriter::new(pretty);
    let mut buf = Vec::new();
    let opts = WriteOptions {
        pretty,
        ..WriteOptions::default()
    };
    writer.write_with_options(ds, doc, &mut buf, &opts)?;
    String::from_utf8(buf).map_err(|e| DatjitError::Output(e.to_string()))
}

/// Render a slice of [`Value`]s as a pretty JSON array, preserving exact [`Value::Decimal`] scale.
pub fn values_to_json_pretty(values: &[Value]) -> Result<String, DatjitError> {
    let refs: Vec<JsonValueRef<'_>> = values.iter().map(JsonValueRef).collect();
    serde_json::to_string_pretty(&refs).map_err(|e| DatjitError::Output(e.to_string()))
}

/// Serialize a [`SchemaSummary`] as deterministic pretty JSON with a trailing newline.
pub fn schema_summary_to_json(summary: &SchemaSummary) -> Result<String, DatjitError> {
    let mut s =
        serde_json::to_string_pretty(summary).map_err(|e| DatjitError::Output(e.to_string()))?;
    s.push('\n');
    Ok(s)
}

/// Serialize a [`SchemaSummary`] as deterministic YAML with keys matching the JSON schema.
pub fn schema_summary_to_yaml(summary: &SchemaSummary) -> Result<String, DatjitError> {
    serde_yaml::to_string(summary).map_err(|e| DatjitError::Output(e.to_string()))
}

/// Serialize a [`SchemaDiff`] as deterministic pretty JSON with a trailing newline.
pub fn schema_diff_to_json(diff: &SchemaDiff) -> Result<String, DatjitError> {
    let mut s =
        serde_json::to_string_pretty(diff).map_err(|e| DatjitError::Output(e.to_string()))?;
    s.push('\n');
    Ok(s)
}

/// Load a [`SchemaSummary`] from an exported JSON or YAML summary file or a YAML DDL schema.
///
/// Paths ending in `.json` are parsed directly as JSON summaries. Other paths are read as
/// an exported summary when they have its exact shape (YAML being a superset of JSON), and
/// as a DDL schema otherwise.
pub fn load_schema_summary(
    svc: &DatjitService,
    path: impl AsRef<Path>,
) -> Result<SchemaSummary, DatjitError> {
    let path = path.as_ref();
    let located = |e: DatjitError| match e {
        DatjitError::Parse { location, message } => {
            DatjitError::parse(format!("{} ({location})", path.display()), message)
        }
        other => other,
    };
    let text = fs::read_to_string(path)
        .map_err(|e| std::io::Error::new(e.kind(), format!("open {}: {e}", path.display())))?;
    let raw = text.strip_prefix('\u{feff}').unwrap_or(&text);
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
    {
        return serde_json::from_str::<SchemaSummary>(raw)
            .map_err(|e| DatjitError::parse(path.display().to_string(), e.to_string()));
    }
    check_yaml(raw).map_err(located)?;
    if let Ok(summary) = serde_yaml::from_str::<SchemaSummary>(raw) {
        return Ok(summary);
    }
    let doc = svc.parse(raw).map_err(located)?;
    Ok(svc.schema_summary(&doc))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEMA: &str = r#"
domain: helpers_test
seed: 7
volume:
  Item: 2
entities:
  Item:
    id: uuid @primary
    title: product.title
"#;

    #[test]
    fn deeply_nested_summary_files_are_refused_before_yaml_reads_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("summary.yaml");
        fs::write(&path, "{".repeat(500_000)).expect("write");
        let err = load_schema_summary(&DatjitService::new_default(), &path)
            .expect_err("nested too deep")
            .to_string();
        assert!(err.contains("summary.yaml"), "{err}");
        assert!(err.contains("nested deeper than"), "{err}");
    }

    #[test]
    fn one_call_string_helpers_work() {
        let opts = GenerateOptions {
            seed: Some(42),
            ..Default::default()
        };
        let doc = validate_string(SCHEMA).expect("validate");
        assert_eq!(doc.domain, "helpers_test");

        let (ds, _) = generate_string(SCHEMA, &opts).expect("generate_string");
        assert_eq!(ds.entities["Item"].row_count(), 2);

        let rows = generate_rows_string(SCHEMA, "Item", &opts).expect("generate_rows_string");
        assert_eq!(rows.len(), 2);
        assert!(generate_rows_string(SCHEMA, "Missing", &opts).is_err());

        let j1 = generate_json_string(SCHEMA, &opts).expect("json 1");
        let j2 = generate_json_string(SCHEMA, &opts).expect("json 2");
        assert_eq!(j1, j2);
    }

    #[test]
    fn file_helpers_and_schema_summary_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let schema_path = dir.path().join("schema.yaml");
        let out_path = dir.path().join("out.json");
        let sum_path = dir.path().join("summary.json");
        fs::write(&schema_path, SCHEMA).expect("write schema");

        validate_file(&schema_path).expect("validate_file");
        let opts = GenerateOptions {
            seed: Some(9),
            ..Default::default()
        };
        let rows = generate_rows_file(&schema_path, "Item", &opts).expect("rows_file");
        assert_eq!(rows.len(), 2);

        let json = generate_json_file(&schema_path, &opts).expect("json_file");
        assert!(json.contains("\"Item\""));

        write_file(
            &out_path,
            &schema_path,
            "json",
            &opts,
            &WriteOptions::default(),
        )
        .expect("write_file");
        assert_eq!(fs::read_to_string(&out_path).expect("read out"), json);

        let svc = DatjitService::new_default();
        let sum_from_yaml = load_schema_summary(&svc, &schema_path).expect("load yaml");
        let sum_json = schema_summary_to_json(&sum_from_yaml).expect("to json");
        fs::write(&sum_path, &sum_json).expect("write sum");
        let sum_from_json = load_schema_summary(&svc, &sum_path).expect("load json");
        assert_eq!(sum_from_yaml, sum_from_json);

        let yaml_path = dir.path().join("summary.yaml");
        fs::write(
            &yaml_path,
            schema_summary_to_yaml(&sum_from_yaml).expect("to yaml"),
        )
        .expect("write yaml summary");
        let reloaded = load_schema_summary(&svc, &yaml_path).expect("load yaml summary");
        assert_eq!(sum_from_yaml, reloaded);

        let missing = load_schema_summary(&svc, dir.path().join("nope.yaml"))
            .expect_err("missing file")
            .to_string();
        assert!(missing.contains("nope.yaml"), "{missing}");

        // Unknown format fails before creating or truncating the output file.
        let bad_out = dir.path().join("should_not_exist/out.parquet");
        let err = write_file(
            &bad_out,
            &schema_path,
            "parquet",
            &opts,
            &WriteOptions::default(),
        )
        .expect_err("unknown format must fail");
        assert!(err.to_string().contains("unknown format"));
        assert!(!bad_out.exists());
        assert!(!bad_out.parent().expect("parent").exists());

        let direct_json_path = dir.path().join("nested").join("direct.json");
        write_json_file(&direct_json_path, SCHEMA, &opts).expect("write_json_file");
        assert_eq!(fs::read_to_string(&direct_json_path).expect("read"), json);
    }

    #[test]
    fn values_to_json_pretty_preserves_exact_decimal_scale() {
        use rust_decimal::Decimal;
        use std::str::FromStr;
        let vals = vec![
            Value::Decimal(Decimal::from_str("12.50").unwrap()),
            Value::Decimal(Decimal::from_str("12345678901234567890.123456").unwrap()),
        ];
        let rendered = values_to_json_pretty(&vals).expect("pretty json");
        assert!(rendered.contains("12.50"), "got:\n{rendered}");
        assert!(
            rendered.contains("12345678901234567890.123456"),
            "got:\n{rendered}"
        );
    }
}
