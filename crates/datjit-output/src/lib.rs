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
