//! Public library facade and embeddable runtime for the `datjit` synthetic data engine.
//!
//! - [`DatjitService`] and [`ServiceBuilder`] wire parsing, static validation, deterministic
//!   generation, output writing, corpus introspection, and schema analysis.
//! - [`helpers`] provides one-call string and file convenience functions.
//! - [`runtime`] provides the immutable, `Send + Sync` [`DatjitRuntime`] and
//!   [`DocumentCompiler`] for embedding `datjit` in DSLs, MCP servers, and test suites.

pub mod helpers;
pub mod runtime;
pub mod service;

pub use helpers::{
    dataset_to_json, generate_file, generate_json_file, generate_json_string, generate_rows_file,
    generate_rows_string, generate_string, load_schema_summary, schema_diff_to_json,
    schema_summary_to_json, schema_summary_to_yaml, validate_file, validate_string,
    values_to_json_pretty, write_file, write_json_file,
};
pub use runtime::{
    CompileFn, DatjitRuntime, DocumentCompiler, RowsRequest, RunOptions, Runtime, ValueRequest,
};
pub use service::{
    check_volume_overrides, is_corpus_error, is_generation_error, is_parse_error,
    is_validation_error, planned_entity_rows, planned_total_rows, resolve_volumes, DatjitService,
    ServiceBuilder, DEFAULT_ENTITY_VOLUME,
};

// Re-export stable domain & port types so callers can depend solely on `datjit`.
pub use datjit_core::error::DatjitError;
pub use datjit_core::introspect::{
    diff_schema_summaries, format_deps_dot, format_deps_mermaid, format_deps_text,
    format_diff_text, DepEdge, DependencyGraph, EdgeKind, EntityInspection, EnumSummary,
    FieldSummary, Inspection, SchemaChange, SchemaDiff, SchemaEntitySummary, SchemaSummary,
    VolumeSummary,
};
pub use datjit_core::model::{
    list_len, tool_inference, BinaryOp, CountSpec, DdlDocument, Decorator, Entity, EnumDef,
    Expression, Field, LiteralValue, PatternKind, Rule, RuleExpression, VolumeSpec,
};
pub use datjit_core::ports::{
    Clock, CollectingWarningSink, CorpusEntry, CorpusProvider, DataGenerator, DdlParser,
    EntityData, FixedClock, GenerateOptions, GeneratedDataSet, GenerationProfile, LlmProvider,
    LlmRequest, NoopWarningSink, OutputWriter, SqlIndexMode, SystemClock, WarningSink,
    WriteOptions,
};
pub use datjit_core::regex_subset::{parse_regex, RegexNode};
pub use datjit_core::types::{
    CompoundType, EnumRef, PrimitiveType, ReferenceType, SemanticType, TypeExpr,
};
pub use datjit_core::util::parse_seed_str;
pub use datjit_core::value::Value;
pub use datjit_output::encode::JsonValueRef;
pub use datjit_output::SqlDialect;
pub use indexmap::IndexMap;
