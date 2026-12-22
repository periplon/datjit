//! Public application facade ([`DatjitService`]) and [`ServiceBuilder`].
//!
//! Wires concrete adapters (`datjit-parser`, `datjit-generator`, `datjit-output`,
//! `datjit-corpus`) behind `datjit-core` ports while keeping every operation
//! immutable, `Send + Sync`, and deterministic.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use indexmap::IndexMap;

use datjit_core::error::DatjitError;
use datjit_core::introspect::{self, DependencyGraph, Inspection, SchemaDiff, SchemaSummary};
use datjit_core::model::{tool_inference, DdlDocument};
use datjit_core::normalize::normalize_document;
use datjit_core::plan::resolve_entity_volume;
pub use datjit_core::plan::resolve_volumes;
use datjit_core::ports::{
    Clock, CorpusProvider, DataGenerator, DdlParser, FixedClock, GenerateOptions, GeneratedDataSet,
    GenerationProfile, LlmProvider, NoopWarningSink, OutputWriter, WarningSink, WriteOptions,
};
use datjit_core::validate::validate_document;
use datjit_corpus::CorpusRegistry;
use datjit_generator::GenerationEngine;
use datjit_output::{CsvWriter, JsonWriter, NdJsonWriter, SqlWriter, YamlWriter};
use datjit_parser::YamlParser;

/// Default row volume used by [`GenerationEngine`] when neither overrides nor the
/// document declare a volume for an entity.
///
/// Re-exported from [`datjit_core::plan::DEFAULT_ENTITY_VOLUME`] as the single
/// source of truth across planning, introspection, generation, and CLI output.
pub use datjit_core::plan::DEFAULT_ENTITY_VOLUME;

/// Public facade tying together parsing, validation, generation, output writing,
/// corpus introspection, and schema analysis.
///
/// # Example
///
/// ```
/// use datjit::{DatjitService, WriteOptions};
///
/// let schema = r#"
/// domain: docs_example
/// seed: 42
/// volume:
///   User: 2
/// entities:
///   User:
///     id: uuid @primary
///     email: email
/// "#;
///
/// let svc = DatjitService::new_default();
/// let doc = svc.parse(schema).unwrap();
/// svc.validate(&doc).unwrap();
/// let ds = svc.generate(&doc).unwrap();
/// assert_eq!(ds.entities["User"].row_count(), 2);
///
/// let mut buf = Vec::new();
/// svc.write(&ds, Some(&doc), "json", &mut buf, &WriteOptions::default()).unwrap();
/// assert!(String::from_utf8(buf).unwrap().contains("\"User\""));
/// ```
#[derive(Clone)]
pub struct DatjitService {
    parser: Arc<dyn DdlParser>,
    generator: Arc<dyn DataGenerator>,
    writers: BTreeMap<&'static str, Arc<dyn OutputWriter>>,
    corpus: Arc<dyn CorpusProvider>,
    seed: Option<u64>,
    locale: Option<String>,
    volumes: IndexMap<String, usize>,
    dirty_rate: Option<f64>,
    profile: GenerationProfile,
    /// Ports of the built-in engine; `None` when a custom [`DataGenerator`] was injected.
    engine_ports: Option<EnginePorts>,
}

/// Ports needed to rebuild the built-in [`GenerationEngine`] around another [`WarningSink`].
#[derive(Clone)]
struct EnginePorts {
    llm: Option<Arc<dyn LlmProvider>>,
    clock: Arc<dyn Clock>,
}

impl EnginePorts {
    fn engine(
        &self,
        corpus: &Arc<dyn CorpusProvider>,
        warnings: Arc<dyn WarningSink>,
    ) -> Arc<dyn DataGenerator> {
        let mut engine = GenerationEngine::new(Arc::clone(corpus))
            .with_clock(Arc::clone(&self.clock))
            .with_warning_sink(warnings);
        if let Some(llm) = &self.llm {
            engine = engine.with_llm(Arc::clone(llm));
        }
        Arc::new(engine)
    }
}

impl DatjitService {
    /// Construct a [`DatjitService`] wired with deterministic offline defaults:
    /// - [`YamlParser`]
    /// - [`CorpusRegistry::embedded_only`] (`en-US`, zero filesystem reads)
    /// - [`GenerationEngine`] with [`FixedClock::default`] and [`NoopWarningSink`]
    /// - Built-in writers: `csv`, `json`, `ndjson`, `sql`, `yaml`
    ///
    /// Infallible: default wiring cannot fail.
    pub fn new_default() -> Self {
        let corpus: Arc<dyn CorpusProvider> = Arc::new(CorpusRegistry::embedded_only("en-US"));
        let ports = EnginePorts {
            llm: None,
            clock: Arc::new(FixedClock::default()),
        };
        let generator = ports.engine(&corpus, Arc::new(NoopWarningSink));
        Self {
            parser: Arc::new(YamlParser),
            generator,
            writers: default_writers(),
            corpus,
            seed: None,
            locale: None,
            volumes: IndexMap::new(),
            dirty_rate: None,
            profile: GenerationProfile::Realistic,
            engine_ports: Some(ports),
        }
    }

    /// Return a copy of this service whose generation warnings (e.g. `@warn` rules) go to `sink`.
    ///
    /// Corpus, LLM provider, clock, and defaults are shared with `self`. A custom
    /// [`DataGenerator`] reports warnings its own way and is kept unchanged.
    pub fn with_warning_sink(&self, sink: Arc<dyn WarningSink>) -> Self {
        let mut out = self.clone();
        if let Some(ports) = &self.engine_ports {
            out.generator = ports.engine(&self.corpus, sink);
        }
        out
    }

    /// Start constructing a customized [`DatjitService`].
    pub fn builder() -> ServiceBuilder {
        ServiceBuilder::default()
    }

    /// Parse a YAML DDL schema string into a normalized [`DdlDocument`].
    ///
    /// A leading UTF-8 byte order mark is ignored.
    pub fn parse(&self, yaml: &str) -> Result<DdlDocument, DatjitError> {
        let mut doc = self
            .parser
            .parse(yaml.strip_prefix('\u{feff}').unwrap_or(yaml))?;
        normalize_document(&mut doc);
        Ok(doc)
    }

    /// Run all static validation checks against `doc`, including custom corpus key lookup.
    pub fn validate(&self, doc: &DdlDocument) -> Result<(), DatjitError> {
        validate_document(doc, Some(self.corpus.as_ref()))
    }

    /// Non-fatal schema warnings. The library never prints them: the CLI, REPL, and MCP
    /// `validate` and `generate` commands show them.
    pub fn lint(&self, doc: &DdlDocument) -> Vec<String> {
        datjit_core::validate::lint_document(doc)
    }

    /// Generate a dataset using this service's configured defaults without mutating `doc`.
    pub fn generate(&self, doc: &DdlDocument) -> Result<GeneratedDataSet, DatjitError> {
        let opts = self.default_generate_options();
        self.generator.generate_with_options(doc, &opts)
    }

    /// Generate a dataset by merging per-call `opts` on top of this service's defaults.
    ///
    /// Never mutates `doc`. Validates `opts.dirty_rate` when provided, and rejects
    /// `opts.volumes` entries naming entities that `doc` does not declare.
    pub fn generate_with_options(
        &self,
        doc: &DdlDocument,
        opts: &GenerateOptions,
    ) -> Result<GeneratedDataSet, DatjitError> {
        if let Some(rate) = opts.dirty_rate {
            validate_dirty_rate(rate)?;
        }
        check_volume_overrides(doc, &opts.volumes)?;
        let merged = self.merge_generate_options(opts);
        self.generator.generate_with_options(doc, &merged)
    }

    /// Serialize `ds` to `dest` using the named output format.
    ///
    /// Format lookup is case-insensitive and recognizes standard aliases
    /// (`jsonl` -> `ndjson`, `yml` -> `yaml`).
    pub fn write(
        &self,
        ds: &GeneratedDataSet,
        doc: Option<&DdlDocument>,
        format: &str,
        dest: &mut dyn Write,
        opts: &WriteOptions,
    ) -> Result<(), DatjitError> {
        let canonical = self.resolve_format(format).ok_or_else(|| {
            DatjitError::validation(format!(
                "unknown format {format:?} (available: {})",
                self.formats().join(", ")
            ))
        })?;
        let writer = self.writers.get(canonical).ok_or_else(|| {
            DatjitError::validation(format!(
                "unknown format {format:?} (available: {})",
                self.formats().join(", ")
            ))
        })?;
        writer.write_with_options(ds, doc, dest, opts)
    }

    /// Return all registered output format identifiers in deterministic alphabetical order.
    pub fn formats(&self) -> Vec<&'static str> {
        self.writers.keys().copied().collect()
    }

    /// Resolve a user-supplied format string (case-insensitive, supporting `jsonl`/`yml`
    /// aliases) to a registered canonical format identifier.
    pub fn resolve_format(&self, format: &str) -> Option<&'static str> {
        let lower = format.trim().to_ascii_lowercase();
        let candidate = match lower.as_str() {
            "jsonl" => "ndjson",
            "yml" => "yaml",
            other => other,
        };
        self.writers.keys().copied().find(|&k| k == candidate)
    }

    /// Access the configured [`CorpusProvider`].
    pub fn corpus(&self) -> &Arc<dyn CorpusProvider> {
        &self.corpus
    }

    /// Return all sorted corpus keys served by the configured corpus provider.
    pub fn corpus_keys(&self) -> Vec<String> {
        self.corpus.keys()
    }

    /// Produce a structured read-only [`Inspection`] of `doc`.
    pub fn inspect(&self, doc: &DdlDocument) -> Inspection {
        introspect::inspect_document(doc, (!self.volumes.is_empty()).then_some(&self.volumes))
    }

    /// Build a deterministic [`SchemaSummary`] signature for `doc`.
    pub fn schema_summary(&self, doc: &DdlDocument) -> SchemaSummary {
        introspect::build_schema_summary(
            doc,
            self.locale.as_deref(),
            (!self.volumes.is_empty()).then_some(&self.volumes),
        )
    }

    /// Extract the entity-reference [`DependencyGraph`] of `doc`.
    pub fn dependency_graph(&self, doc: &DdlDocument) -> DependencyGraph {
        introspect::build_dependency_graph(doc)
    }

    /// Compare two [`SchemaSummary`] snapshots and classify breaking vs compatible changes.
    pub fn diff_schema_summaries(prev: &SchemaSummary, next: &SchemaSummary) -> SchemaDiff {
        introspect::diff_schema_summaries(prev, next)
    }

    /// Infer CRUD tool definitions and triggers for every entity in `doc` in document order.
    pub fn infer_tools(&self, doc: &DdlDocument) -> Vec<tool_inference::InferredTools> {
        tool_inference::infer_document_tools(doc)
    }

    fn default_generate_options(&self) -> GenerateOptions {
        GenerateOptions {
            seed: self.seed,
            locale: self.locale.clone(),
            volumes: self.volumes.clone(),
            profile: Some(self.profile),
            dirty_rate: self.dirty_rate,
            dirty_kinds: Vec::new(),
            entity_filter: None,
            max_work: None,
        }
    }

    fn merge_generate_options(&self, opts: &GenerateOptions) -> GenerateOptions {
        let mut volumes = self.volumes.clone();
        for (entity, count) in &opts.volumes {
            volumes.insert(entity.clone(), *count);
        }
        let profile = Some(opts.profile.unwrap_or(self.profile));
        GenerateOptions {
            seed: opts.seed.or(self.seed),
            locale: opts
                .locale
                .as_ref()
                .filter(|s| !s.is_empty())
                .cloned()
                .or_else(|| self.locale.clone()),
            volumes,
            profile,
            dirty_rate: opts.dirty_rate.or(self.dirty_rate),
            dirty_kinds: opts.dirty_kinds.clone(),
            entity_filter: opts.entity_filter.clone(),
            max_work: opts.max_work,
        }
    }
}

impl Default for DatjitService {
    fn default() -> Self {
        Self::new_default()
    }
}

/// Fluent builder for constructing a customized [`DatjitService`].
///
/// # Example
///
/// ```
/// use datjit::{DatjitService, GenerationProfile};
///
/// let svc = DatjitService::builder()
///     .with_seed(7)
///     .with_profile(GenerationProfile::Edge)
///     .with_volume("Item", 3)
///     .build()
///     .unwrap();
///
/// let doc = svc
///     .parse("domain: demo\nentities:\n  Item:\n    id: uuid @primary\n    label: string\n")
///     .unwrap();
/// let ds = svc.generate(&doc).unwrap();
/// assert_eq!(ds.entities["Item"].row_count(), 3);
/// ```
#[derive(Default)]
pub struct ServiceBuilder {
    parser: Option<Arc<dyn DdlParser>>,
    generator: Option<Arc<dyn DataGenerator>>,
    writers: Option<BTreeMap<&'static str, Arc<dyn OutputWriter>>>,
    corpus: Option<Arc<dyn CorpusProvider>>,
    overlay_dir: Option<PathBuf>,
    llm: Option<Arc<dyn LlmProvider>>,
    clock: Option<Arc<dyn Clock>>,
    warning_sink: Option<Arc<dyn WarningSink>>,
    seed: Option<u64>,
    locale: Option<String>,
    volumes: IndexMap<String, usize>,
    dirty_rate: Option<f64>,
    profile: GenerationProfile,
}

impl ServiceBuilder {
    /// Override the [`DdlParser`] adapter.
    pub fn with_parser(mut self, parser: Arc<dyn DdlParser>) -> Self {
        self.parser = Some(parser);
        self
    }

    /// Override the [`DataGenerator`] adapter.
    pub fn with_generator(mut self, generator: Arc<dyn DataGenerator>) -> Self {
        self.generator = Some(generator);
        self
    }

    /// Register or replace an [`OutputWriter`] under its [`OutputWriter::format`] key.
    pub fn with_writer(mut self, writer: Arc<dyn OutputWriter>) -> Self {
        let map = self.writers.get_or_insert_with(default_writers);
        map.insert(writer.format(), writer);
        self
    }

    /// Inject a custom [`CorpusProvider`]. Clears any previously configured overlay directory.
    pub fn with_corpus(mut self, corpus: Arc<dyn CorpusProvider>) -> Self {
        self.corpus = Some(corpus);
        self.overlay_dir = None;
        self
    }

    /// Configure a filesystem overlay directory for the built-in [`CorpusRegistry`].
    pub fn with_overlay_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.overlay_dir = Some(dir.into());
        self.corpus = None;
        self
    }

    /// Inject an [`LlmProvider`] for live `@llm` / `@llm_values` generation.
    pub fn with_llm(mut self, llm: Arc<dyn LlmProvider>) -> Self {
        self.llm = Some(llm);
        self
    }

    /// Pin the default deterministic seed for generated datasets.
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.seed = Some(seed);
        self
    }

    /// Pin the default locale override.
    pub fn with_locale(mut self, locale: impl Into<String>) -> Self {
        self.locale = Some(locale.into());
        self
    }

    /// Override the row count for a single entity.
    pub fn with_volume(mut self, entity: impl Into<String>, count: usize) -> Self {
        self.volumes.insert(entity.into(), count);
        self
    }

    /// Merge multiple per-entity row count overrides.
    pub fn with_volumes<I>(mut self, volumes: I) -> Self
    where
        I: IntoIterator<Item = (String, usize)>,
    {
        for (entity, count) in volumes {
            self.volumes.insert(entity, count);
        }
        self
    }

    /// Set the global dirty-data corruption rate (validated in `0.0..=1.0` on [`Self::build`]).
    pub fn with_dirty_rate(mut self, rate: f64) -> Self {
        self.dirty_rate = Some(rate);
        self
    }

    /// Set the default [`GenerationProfile`].
    pub fn with_profile(mut self, profile: GenerationProfile) -> Self {
        self.profile = profile;
        self
    }

    /// Inject a custom [`Clock`] port (defaults to [`FixedClock::default`]).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Inject a custom [`WarningSink`] port (defaults to [`NoopWarningSink`]).
    pub fn with_warning_sink(mut self, sink: Arc<dyn WarningSink>) -> Self {
        self.warning_sink = Some(sink);
        self
    }

    /// Validate builder options and assemble a [`DatjitService`].
    ///
    /// Fails when [`Self::with_generator`] is combined with an LLM provider, clock, or
    /// warning sink: those ports belong to the built-in engine and would have no effect.
    pub fn build(self) -> Result<DatjitService, DatjitError> {
        if let Some(rate) = self.dirty_rate {
            validate_dirty_rate(rate)?;
        }

        let effective_locale = self
            .locale
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("en-US");

        let corpus: Arc<dyn CorpusProvider> = match (self.corpus, self.overlay_dir) {
            (Some(c), _) => c,
            (None, Some(dir)) => Arc::new(CorpusRegistry::with_overlay_dir(effective_locale, dir)),
            (None, None) => Arc::new(CorpusRegistry::embedded_only(effective_locale)),
        };

        let (generator, engine_ports) = match self.generator {
            Some(custom) => {
                let ignored: Vec<&str> = [
                    ("with_llm", self.llm.is_some()),
                    ("with_clock", self.clock.is_some()),
                    ("with_warning_sink", self.warning_sink.is_some()),
                ]
                .into_iter()
                .filter_map(|(name, set)| set.then_some(name))
                .collect();
                if !ignored.is_empty() {
                    return Err(DatjitError::validation(format!(
                        "with_generator cannot be combined with {}: configure the custom generator directly",
                        ignored.join(", ")
                    )));
                }
                (custom, None)
            }
            None => {
                let ports = EnginePorts {
                    llm: self.llm,
                    clock: self
                        .clock
                        .unwrap_or_else(|| Arc::new(FixedClock::default())),
                };
                let sink = self
                    .warning_sink
                    .unwrap_or_else(|| Arc::new(NoopWarningSink));
                (ports.engine(&corpus, sink), Some(ports))
            }
        };

        Ok(DatjitService {
            parser: self.parser.unwrap_or_else(|| Arc::new(YamlParser)),
            generator,
            writers: self.writers.unwrap_or_else(default_writers),
            corpus,
            seed: self.seed,
            locale: self.locale,
            volumes: self.volumes,
            dirty_rate: self.dirty_rate,
            profile: self.profile,
            engine_ports,
        })
    }
}

/// Reject volume overrides naming entities that `doc` does not declare.
pub fn check_volume_overrides(
    doc: &DdlDocument,
    overrides: &IndexMap<String, usize>,
) -> Result<(), DatjitError> {
    let unknown: Vec<String> = overrides
        .keys()
        .filter(|name| !doc.entities.contains_key(name.as_str()))
        .map(|name| format!("{name:?}"))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let available: Vec<&str> = doc.entities.keys().map(String::as_str).collect();
    Err(DatjitError::validation(format!(
        "unknown entity {} in volume overrides (available: {})",
        unknown.join(", "),
        available.join(", ")
    )))
}

fn default_writers() -> BTreeMap<&'static str, Arc<dyn OutputWriter>> {
    let mut writers: BTreeMap<&'static str, Arc<dyn OutputWriter>> = BTreeMap::new();
    let builtins: [Arc<dyn OutputWriter>; 5] = [
        Arc::new(JsonWriter::default()),
        Arc::new(NdJsonWriter::new()),
        Arc::new(CsvWriter::new()),
        Arc::new(YamlWriter::new()),
        Arc::new(SqlWriter::default()),
    ];
    for w in builtins {
        writers.insert(w.format(), w);
    }
    writers
}

fn validate_dirty_rate(rate: f64) -> Result<(), DatjitError> {
    if !rate.is_finite() || !(0.0..=1.0).contains(&rate) {
        return Err(DatjitError::validation(format!(
            "dirty_rate must be between 0.0 and 1.0, got {rate}"
        )));
    }
    Ok(())
}

/// Compute the effective planned row count for a single entity, matching
/// [`GenerationEngine`]'s resolution order (see [`resolve_volumes`]).
pub fn planned_entity_rows(
    entity: &str,
    doc: &DdlDocument,
    overrides: &IndexMap<String, usize>,
) -> usize {
    resolve_entity_volume(doc, entity, overrides)
}

/// Compute the total planned rows across all entities in `doc` using saturating
/// addition so adversarial overrides cannot overflow.
pub fn planned_total_rows(doc: &DdlDocument, overrides: &IndexMap<String, usize>) -> usize {
    resolve_volumes(doc, overrides)
        .values()
        .fold(0usize, |acc, rows| acc.saturating_add(*rows))
}

/// Report whether `err` represents a DDL parse error.
pub fn is_parse_error(err: &DatjitError) -> bool {
    matches!(err, DatjitError::Parse { .. })
}

/// Report whether `err` represents a static schema validation error.
pub fn is_validation_error(err: &DatjitError) -> bool {
    matches!(
        err,
        DatjitError::Validation { .. }
            | DatjitError::UnknownEntity(_)
            | DatjitError::UnknownEnum(_)
            | DatjitError::CircularDependency(_)
    )
}

/// Report whether `err` represents a runtime generation or constraint error.
pub fn is_generation_error(err: &DatjitError) -> bool {
    matches!(
        err,
        DatjitError::Generation(_)
            | DatjitError::ConstraintViolationAnnotated { .. }
            | DatjitError::UniquenessExhausted { .. }
    )
}

/// Report whether `err` represents a corpus loading or sampling error.
pub fn is_corpus_error(err: &DatjitError) -> bool {
    matches!(err, DatjitError::Corpus(_))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINI_SCHEMA: &str = r#"
domain: service_test
seed: 42
volume:
  User: 3
entities:
  User:
    id: uuid @primary
    name: person.full
    email: email
"#;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn service_is_send_and_sync() {
        assert_send_sync::<DatjitService>();
    }

    #[test]
    fn default_service_formats_and_roundtrip() {
        let svc = DatjitService::new_default();
        assert_eq!(svc.formats(), vec!["csv", "json", "ndjson", "sql", "yaml"]);
        assert_eq!(svc.resolve_format("JSON"), Some("json"));
        assert_eq!(svc.resolve_format("jsonl"), Some("ndjson"));
        assert_eq!(svc.resolve_format("YML"), Some("yaml"));
        assert_eq!(svc.resolve_format("parquet"), None);
        assert!(!svc.corpus_keys().is_empty());

        let doc = svc.parse(MINI_SCHEMA).expect("parse");
        svc.validate(&doc).expect("validate");
        let ds = svc.generate(&doc).expect("generate");
        assert_eq!(ds.entities["User"].row_count(), 3);

        let mut buf = Vec::new();
        svc.write(&ds, Some(&doc), "json", &mut buf, &WriteOptions::default())
            .expect("write");
        let parsed: serde_json::Value = serde_json::from_slice(&buf).expect("valid json");
        assert_eq!(parsed["User"].as_array().map(Vec::len), Some(3));
    }

    #[test]
    fn builder_rejects_invalid_dirty_rate() {
        for bad in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
            let err = DatjitService::builder()
                .with_dirty_rate(bad)
                .build()
                .err()
                .expect("invalid rate must fail");
            assert!(is_validation_error(&err));
        }

        assert!(DatjitService::builder()
            .with_dirty_rate(0.0)
            .build()
            .is_ok());
        assert!(DatjitService::builder()
            .with_dirty_rate(0.5)
            .build()
            .is_ok());
        assert!(DatjitService::builder()
            .with_dirty_rate(1.0)
            .build()
            .is_ok());
    }

    #[test]
    fn error_predicates_classify_variants() {
        assert!(is_parse_error(&DatjitError::parse("root", "bad")));
        assert!(is_validation_error(&DatjitError::validation("bad")));
        assert!(is_validation_error(&DatjitError::UnknownEntity("X".into())));
        assert!(is_generation_error(&DatjitError::Generation("boom".into())));
        assert!(is_corpus_error(&DatjitError::Corpus("missing".into())));
    }

    #[test]
    fn planned_total_rows_saturates_without_overflow() {
        let svc = DatjitService::new_default();
        let doc = svc.parse(MINI_SCHEMA).expect("parse");
        let mut overrides = IndexMap::new();
        overrides.insert("User".to_string(), usize::MAX);
        assert_eq!(planned_total_rows(&doc, &overrides), usize::MAX);
    }

    #[test]
    fn per_call_realistic_profile_overrides_service_hostile_profile() {
        let hostile_svc = DatjitService::builder()
            .with_seed(42)
            .with_profile(GenerationProfile::Hostile)
            .build()
            .expect("hostile service");
        let realistic_svc = DatjitService::builder()
            .with_seed(42)
            .with_profile(GenerationProfile::Realistic)
            .build()
            .expect("realistic service");

        let schema = r#"
domain: profile_override
volume:
  Item: 25
entities:
  Item:
    id: uuid @primary
    label: string
"#;
        let doc = realistic_svc.parse(schema).expect("parse");

        let baseline = realistic_svc.generate(&doc).expect("realistic baseline");
        let overridden = hostile_svc
            .generate_with_options(
                &doc,
                &GenerateOptions {
                    profile: Some(GenerationProfile::Realistic),
                    ..Default::default()
                },
            )
            .expect("overridden realistic");
        assert_eq!(
            baseline.entities["Item"].rows,
            overridden.entities["Item"].rows
        );

        // Passing profile: None inherits the service's Hostile profile.
        let inherited = hostile_svc
            .generate_with_options(&doc, &GenerateOptions::default())
            .expect("inherited hostile");
        let direct_hostile = hostile_svc.generate(&doc).expect("direct hostile");
        assert_eq!(
            inherited.entities["Item"].rows,
            direct_hostile.entities["Item"].rows
        );
        assert_ne!(
            inherited.entities["Item"].rows,
            baseline.entities["Item"].rows
        );
    }

    #[test]
    fn unknown_volume_override_is_rejected() {
        let svc = DatjitService::new_default();
        let doc = svc.parse(MINI_SCHEMA).expect("parse");
        let opts = GenerateOptions {
            volumes: IndexMap::from([("Usr".to_string(), 1)]),
            ..Default::default()
        };
        let err = svc
            .generate_with_options(&doc, &opts)
            .expect_err("unknown entity");
        assert!(err.to_string().contains("\"Usr\""), "{err}");
        assert!(err.to_string().contains("available: User"), "{err}");
    }

    #[test]
    fn parse_ignores_utf8_bom() {
        let svc = DatjitService::new_default();
        let doc = svc
            .parse(&format!("\u{feff}{}", MINI_SCHEMA.trim_start()))
            .expect("BOM-prefixed schema");
        assert_eq!(doc.domain, "service_test");
    }

    struct EmptyGenerator;

    impl DataGenerator for EmptyGenerator {
        fn generate_with_options(
            &self,
            _doc: &DdlDocument,
            _opts: &GenerateOptions,
        ) -> Result<GeneratedDataSet, DatjitError> {
            Ok(GeneratedDataSet::new())
        }
    }

    #[test]
    fn builder_rejects_ports_a_custom_generator_would_ignore() {
        let err = DatjitService::builder()
            .with_generator(Arc::new(EmptyGenerator))
            .with_warning_sink(Arc::new(NoopWarningSink))
            .build()
            .err()
            .expect("conflicting options");
        assert!(err.to_string().contains("with_warning_sink"), "{err}");
        assert!(DatjitService::builder()
            .with_generator(Arc::new(EmptyGenerator))
            .build()
            .is_ok());
    }

    #[test]
    fn with_warning_sink_redirects_rule_warnings_without_changing_rows() {
        use datjit_core::ports::CollectingWarningSink;

        let svc = DatjitService::builder().with_seed(3).build().expect("svc");
        let doc = svc
            .parse("domain: w\nvolume: {U: 2}\nentities:\n  U:\n    id: uuid @primary\n    a: int @range(1..5)\nrules:\n  - \"U.a > 10 @warn\"\n")
            .expect("parse");
        let sink = Arc::new(CollectingWarningSink::new());
        let warned = svc
            .with_warning_sink(sink.clone())
            .generate(&doc)
            .expect("generate");
        assert_eq!(sink.warnings().len(), 1, "{:?}", sink.warnings());
        assert_eq!(
            warned.entities["U"].rows,
            svc.generate(&doc).expect("generate").entities["U"].rows
        );
    }
}
