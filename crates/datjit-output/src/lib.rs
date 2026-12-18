//! Deterministic output format writers implementing
//! [`datjit_core::ports::OutputWriter`].
//!
//! Supports JSON ([`JsonWriter`]), newline-delimited JSON ([`NdJsonWriter`]),
//! CSV ([`CsvWriter`]), YAML ([`YamlWriter`]), and multi-dialect SQL DDL/DML
//! ([`SqlWriter`] for PostgreSQL, MySQL, and SQLite), preserving exact
//! `Decimal` scale and deterministic entity/column ordering.

pub mod csv_writer;
pub mod encode;
pub mod json_writer;
pub mod ndjson_writer;
pub mod sql_writer;
pub mod yaml_writer;

pub use csv_writer::CsvWriter;
pub use json_writer::JsonWriter;
pub use ndjson_writer::NdJsonWriter;
pub use sql_writer::{SqlDialect, SqlWriter};
pub use yaml_writer::YamlWriter;

/// Supported output formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Json,
    Csv,
    NdJson,
    Yaml,
    Sql,
}

impl std::str::FromStr for OutputFormat {
    type Err = datjit_core::error::DatjitError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "json" => Ok(Self::Json),
            "csv" => Ok(Self::Csv),
            "ndjson" | "jsonl" => Ok(Self::NdJson),
            "yaml" | "yml" => Ok(Self::Yaml),
            "sql" => Ok(Self::Sql),
            other => Err(datjit_core::error::DatjitError::Output(format!(
                "unsupported output format: {other}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use datjit_core::error::DatjitError;

    #[test]
    fn test_output_format_from_str_variants_and_aliases() {
        assert_eq!("json".parse::<OutputFormat>().unwrap(), OutputFormat::Json);
        assert_eq!("csv".parse::<OutputFormat>().unwrap(), OutputFormat::Csv);
        assert_eq!(
            "ndjson".parse::<OutputFormat>().unwrap(),
            OutputFormat::NdJson
        );
        assert_eq!(
            "jsonl".parse::<OutputFormat>().unwrap(),
            OutputFormat::NdJson
        );
        assert_eq!("yaml".parse::<OutputFormat>().unwrap(), OutputFormat::Yaml);
        assert_eq!("yml".parse::<OutputFormat>().unwrap(), OutputFormat::Yaml);
        assert_eq!("sql".parse::<OutputFormat>().unwrap(), OutputFormat::Sql);
    }

    #[test]
    fn test_output_format_from_str_case_insensitive() {
        assert_eq!("JSON".parse::<OutputFormat>().unwrap(), OutputFormat::Json);
        assert_eq!("Csv".parse::<OutputFormat>().unwrap(), OutputFormat::Csv);
        assert_eq!(
            "NdJson".parse::<OutputFormat>().unwrap(),
            OutputFormat::NdJson
        );
        assert_eq!(
            "JSONL".parse::<OutputFormat>().unwrap(),
            OutputFormat::NdJson
        );
        assert_eq!("YAML".parse::<OutputFormat>().unwrap(), OutputFormat::Yaml);
        assert_eq!("Yml".parse::<OutputFormat>().unwrap(), OutputFormat::Yaml);
        assert_eq!("SQL".parse::<OutputFormat>().unwrap(), OutputFormat::Sql);
    }

    #[test]
    fn test_output_format_from_str_invalid() {
        for invalid in ["", "xml", "parquet", "json "] {
            let err = invalid.parse::<OutputFormat>().unwrap_err();
            assert!(
                matches!(err, DatjitError::Output(ref msg) if msg.contains("unsupported output format")),
                "unexpected error for {invalid:?}: {err:?}"
            );
        }
    }
}
