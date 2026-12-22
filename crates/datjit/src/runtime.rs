//! Embeddable, immutable, `Send + Sync` runtime API for DSLs, MCP tools, and host applications.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use indexmap::IndexMap;

use datjit_core::error::DatjitError;
use datjit_core::model::{DdlDocument, Decorator, Entity, Field, VolumeSpec};
use datjit_core::ports::{GenerateOptions, GeneratedDataSet, GenerationProfile};
use datjit_core::types::{PrimitiveType, SemanticType, TypeExpr};
use datjit_core::value::Value;

use crate::service::DatjitService;

/// Per-call runtime options for [`Runtime::generate_document`] and [`Runtime::generate_entity`].
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub seed: Option<u64>,
    pub locale: Option<String>,
    pub volumes: IndexMap<String, usize>,
    pub entity: Option<String>,
    pub profile: Option<GenerationProfile>,
    pub dirty_rate: Option<f64>,
    /// Optional limit on generation work; see [`GenerateOptions::max_work`].
    pub max_work: Option<u64>,
    /// Optional cooperative cancellation flag checked before validation and before generation.
    pub cancel: Option<Arc<AtomicBool>>,
}

impl RunOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_seed(mut self, seed: u64) -> Self {
        self.seed = Some(seed);
        self
    }

    pub fn with_locale(mut self, locale: impl Into<String>) -> Self {
        self.locale = Some(locale.into());
        self
    }

    pub fn with_volume(mut self, entity: impl Into<String>, count: usize) -> Self {
        self.volumes.insert(entity.into(), count);
        self
    }

    pub fn with_volumes<I>(mut self, volumes: I) -> Self
    where
        I: IntoIterator<Item = (String, usize)>,
    {
        for (entity, count) in volumes {
            self.volumes.insert(entity, count);
        }
        self
    }

    pub fn with_entity(mut self, entity: impl Into<String>) -> Self {
        self.entity = Some(entity.into());
        self
    }

    pub fn with_profile(mut self, profile: GenerationProfile) -> Self {
        self.profile = Some(profile);
        self
    }

    pub fn with_dirty_rate(mut self, rate: f64) -> Self {
        self.dirty_rate = Some(rate);
        self
    }

    pub fn with_max_work(mut self, steps: u64) -> Self {
        self.max_work = Some(steps);
        self
    }

    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = Some(cancel);
        self
    }
}

/// Request payload for [`Runtime::generate_rows`].
#[derive(Debug, Clone)]
pub struct RowsRequest<'a> {
    pub doc: &'a DdlDocument,
    pub entity: String,
    pub seed: Option<u64>,
    pub locale: Option<String>,
    pub volumes: IndexMap<String, usize>,
    pub profile: Option<GenerationProfile>,
    pub dirty_rate: Option<f64>,
    /// Optional limit on generation work; see [`GenerateOptions::max_work`].
    pub max_work: Option<u64>,
    pub cancel: Option<Arc<AtomicBool>>,
}

impl<'a> RowsRequest<'a> {
    pub fn new(doc: &'a DdlDocument, entity: impl Into<String>) -> Self {
        Self {
            doc,
            entity: entity.into(),
            seed: None,
            locale: None,
            volumes: IndexMap::new(),
            profile: None,
            dirty_rate: None,
            max_work: None,
            cancel: None,
        }
    }
}

/// Request payload for [`Runtime::generate_value`].
#[derive(Debug, Clone, Default)]
pub struct ValueRequest {
    /// Explicit DDL type expression. Ignored when `semantic` is set.
    pub type_expr: Option<TypeExpr>,
    /// Semantic type name (e.g. `"email"`, `"person.full"`). Takes precedence over `type_expr`.
    pub semantic: Option<String>,
    /// Optional decorators applied to the synthesized field (e.g. `@range`, `@pattern`).
    pub decorators: Vec<Decorator>,
    /// Optional deterministic seed override.
    pub seed: Option<u64>,
    /// Optional locale override.
    pub locale: Option<String>,
    /// Synthesized field name (defaults to `"value"`).
    pub unique_key: Option<String>,
    /// Optional generation profile.
    pub profile: Option<GenerationProfile>,
    /// Optional limit on generation work; see [`GenerateOptions::max_work`].
    pub max_work: Option<u64>,
    /// Optional cooperative cancellation flag.
    pub cancel: Option<Arc<AtomicBool>>,
}

impl ValueRequest {
    /// Construct a request for a semantic type name (e.g. `"email"`, `"person.full"`).
    pub fn semantic(name: impl Into<String>) -> Self {
        Self {
            semantic: Some(name.into()),
            ..Self::default()
        }
    }

    /// Construct a request for an explicit [`TypeExpr`].
    pub fn typed(type_expr: TypeExpr) -> Self {
        Self {
            type_expr: Some(type_expr),
            ..Self::default()
        }
    }
}

/// Port for compiling an arbitrary host DSL or schema source into a [`DdlDocument`].
pub trait DocumentCompiler<S: ?Sized>: Send + Sync {
    /// Compile `source` into a [`DdlDocument`].
    fn compile(&self, source: &S) -> Result<DdlDocument, DatjitError>;
}

/// Functional [`DocumentCompiler`] adapter wrapping a `Send + Sync` closure or function.
#[derive(Debug, Clone, Copy)]
pub struct CompileFn<F>(pub F);

impl<S, F> DocumentCompiler<S> for CompileFn<F>
where
    S: ?Sized,
    F: Fn(&S) -> Result<DdlDocument, DatjitError> + Send + Sync,
{
    fn compile(&self, source: &S) -> Result<DdlDocument, DatjitError> {
        (self.0)(source)
    }
}

/// Embeddable generation runtime port.
pub trait Runtime: Send + Sync {
    /// Validate and generate a dataset from `doc` without mutating `doc`.
    fn generate_document(
        &self,
        doc: &DdlDocument,
        opts: &RunOptions,
    ) -> Result<GeneratedDataSet, DatjitError>;

    /// Validate and generate rows for a single `entity` from `doc`.
    fn generate_entity(
        &self,
        doc: &DdlDocument,
        entity: &str,
        opts: &RunOptions,
    ) -> Result<Vec<IndexMap<String, Value>>, DatjitError>;

    /// Validate and generate rows for the entity specified in `req`.
    fn generate_rows(
        &self,
        req: &RowsRequest<'_>,
    ) -> Result<Vec<IndexMap<String, Value>>, DatjitError>;

    /// Compile a temporary 1-entity, 1-field document (volume 1) and run it through
    /// the real validation and generation pipeline to produce a single [`Value`].
    ///
    /// Service-wide dirty-data rates do not apply: the value is always clean.
    fn generate_value(&self, req: &ValueRequest) -> Result<Value, DatjitError>;
}

/// Service-backed, immutable, `Send + Sync` [`Runtime`] implementation.
///
/// # Example
///
/// ```
/// use datjit::{DatjitRuntime, RunOptions, Runtime, ValueRequest};
///
/// let rt = DatjitRuntime::new_default();
/// let doc = rt
///     .service()
///     .parse("domain: rt_doc\nvolume:\n  User: 2\nentities:\n  User:\n    id: uuid @primary\n    email: email\n")
///     .unwrap();
///
/// let rows = rt
///     .generate_entity(&doc, "User", &RunOptions::new().with_seed(42))
///     .unwrap();
/// assert_eq!(rows.len(), 2);
///
/// let email = rt
///     .generate_value(&ValueRequest::semantic("email"))
///     .unwrap();
/// assert!(email.as_str().unwrap().contains('@'));
/// ```
#[derive(Clone)]
pub struct DatjitRuntime {
    service: Arc<DatjitService>,
}

impl DatjitRuntime {
    /// Construct a runtime backed by [`DatjitService::new_default`].
    pub fn new_default() -> Self {
        Self {
            service: Arc::new(DatjitService::new_default()),
        }
    }

    /// Construct a runtime wrapping an existing [`DatjitService`].
    pub fn new(service: DatjitService) -> Self {
        Self {
            service: Arc::new(service),
        }
    }

    /// Construct a runtime sharing an `Arc<DatjitService>`.
    pub fn from_arc(service: Arc<DatjitService>) -> Self {
        Self { service }
    }

    /// Access the underlying [`DatjitService`].
    pub fn service(&self) -> &DatjitService {
        &self.service
    }
}

impl Default for DatjitRuntime {
    fn default() -> Self {
        Self::new_default()
    }
}

fn check_cancelled(cancel: Option<&Arc<AtomicBool>>) -> Result<(), DatjitError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(DatjitError::Generation("cancelled".into()));
    }
    Ok(())
}

fn parse_semantic_name(name: &str) -> SemanticType {
    match name.split_once('.') {
        Some((ns, tag)) => SemanticType::new(ns, tag),
        None => SemanticType::new(name, ""),
    }
}

impl Runtime for DatjitRuntime {
    fn generate_document(
        &self,
        doc: &DdlDocument,
        opts: &RunOptions,
    ) -> Result<GeneratedDataSet, DatjitError> {
        check_cancelled(opts.cancel.as_ref())?;

        let entity_filter = opts
            .entity
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if let Some(ref entity) = entity_filter {
            if !doc.entities.contains_key(entity.as_str()) {
                return Err(DatjitError::UnknownEntity(entity.clone()));
            }
        }

        self.service.validate(doc)?;
        check_cancelled(opts.cancel.as_ref())?;

        let gen_opts = GenerateOptions {
            seed: opts.seed,
            locale: opts.locale.clone(),
            volumes: opts.volumes.clone(),
            profile: opts.profile,
            dirty_rate: opts.dirty_rate,
            dirty_kinds: Vec::new(),
            entity_filter,
            max_work: opts.max_work,
        };

        self.service.generate_with_options(doc, &gen_opts)
    }

    fn generate_entity(
        &self,
        doc: &DdlDocument,
        entity: &str,
        opts: &RunOptions,
    ) -> Result<Vec<IndexMap<String, Value>>, DatjitError> {
        check_cancelled(opts.cancel.as_ref())?;
        if entity.is_empty() {
            return Err(DatjitError::UnknownEntity(String::new()));
        }
        let mut entity_opts = opts.clone();
        entity_opts.entity = Some(entity.to_string());
        let ds = self.generate_document(doc, &entity_opts)?;
        ds.entities
            .get(entity)
            .map(|e| e.rows.clone())
            .ok_or_else(|| DatjitError::UnknownEntity(entity.to_string()))
    }

    fn generate_rows(
        &self,
        req: &RowsRequest<'_>,
    ) -> Result<Vec<IndexMap<String, Value>>, DatjitError> {
        let opts = RunOptions {
            seed: req.seed,
            locale: req.locale.clone(),
            volumes: req.volumes.clone(),
            entity: Some(req.entity.clone()),
            profile: req.profile,
            dirty_rate: req.dirty_rate,
            max_work: req.max_work,
            cancel: req.cancel.clone(),
        };
        self.generate_entity(req.doc, &req.entity, &opts)
    }

    fn generate_value(&self, req: &ValueRequest) -> Result<Value, DatjitError> {
        check_cancelled(req.cancel.as_ref())?;

        let field_name = req
            .unique_key
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("value")
            .to_string();

        let type_expr = if let Some(sem) = req.semantic.as_deref().filter(|s| !s.is_empty()) {
            TypeExpr::Semantic(parse_semantic_name(sem))
        } else if let Some(ty) = &req.type_expr {
            ty.clone()
        } else {
            TypeExpr::Primitive(PrimitiveType::Any)
        };

        let mut doc = DdlDocument::new("value_request");
        let mut entity = Entity::new("value_request");
        entity.fields.insert(
            field_name.clone(),
            Field::new(field_name.clone(), type_expr).with_decorators(req.decorators.clone()),
        );
        doc.entities.insert("value_request".into(), entity);
        doc.volume
            .insert("value_request".into(), VolumeSpec::Exact(1));

        let opts = RunOptions {
            seed: req.seed,
            locale: req.locale.clone(),
            volumes: IndexMap::from([("value_request".into(), 1)]),
            entity: Some("value_request".into()),
            profile: req.profile,
            dirty_rate: Some(0.0),
            max_work: req.max_work,
            cancel: req.cancel.clone(),
        };

        // The location inside the synthetic document means nothing to the caller.
        let rows = self
            .generate_entity(&doc, "value_request", &opts)
            .map_err(|e| match e {
                DatjitError::Validation { message, .. } => DatjitError::validation(message),
                other => other,
            })?;
        let first = rows
            .into_iter()
            .next()
            .ok_or_else(|| DatjitError::Generation("no value generated".into()))?;
        first
            .get(&field_name)
            .cloned()
            .ok_or_else(|| DatjitError::Generation("generated row missing value".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::is_validation_error;

    const DOC_YAML: &str = r#"
domain: rt_test
seed: 10
volume:
  Org: 2
  User: 4
entities:
  Org:
    id: uuid @primary
    name: company.name
  User:
    id: uuid @primary
    org: ->Org
    email: email
"#;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn runtime_is_send_and_sync() {
        assert_send_sync::<DatjitRuntime>();
    }

    #[test]
    fn runtime_does_not_mutate_document_and_is_deterministic() {
        let rt = DatjitRuntime::new_default();
        let doc = rt.service().parse(DOC_YAML).expect("parse");
        let snapshot = doc.clone();

        let opts = RunOptions::new()
            .with_seed(99)
            .with_volume("Org", 1)
            .with_volume("User", 3);

        let ds1 = rt.generate_document(&doc, &opts).expect("gen 1");
        let ds2 = rt.generate_document(&doc, &opts).expect("gen 2");
        assert_eq!(doc, snapshot, "caller DdlDocument must never be mutated");
        assert_eq!(ds1.entities["Org"].row_count(), 1);
        assert_eq!(ds1.entities["User"].row_count(), 3);
        assert_eq!(ds1.entities["User"].rows, ds2.entities["User"].rows);

        let mut req = RowsRequest::new(&doc, "User");
        req.seed = Some(99);
        req.volumes.insert("Org".into(), 1);
        req.volumes.insert("User".into(), 3);
        let rows = rt.generate_rows(&req).expect("generate_rows");
        assert_eq!(rows, ds1.entities["User"].rows);
    }

    #[test]
    fn runtime_generate_value_runs_real_pipeline() {
        let rt = DatjitRuntime::new_default();
        let req = ValueRequest {
            semantic: Some("email".into()),
            seed: Some(123),
            ..Default::default()
        };
        let v1 = rt.generate_value(&req).expect("email 1");
        let v2 = rt.generate_value(&req).expect("email 2");
        assert_eq!(v1, v2);
        assert!(v1.as_str().is_some_and(|s| s.contains('@')));

        // Unknown semantic fails validation through the real pipeline.
        let bad = ValueRequest::semantic("no_such.semantic");
        let err = rt.generate_value(&bad).expect_err("unknown semantic");
        assert!(is_validation_error(&err));
    }

    #[test]
    fn max_work_reaches_the_generator_from_every_request_type() {
        #[derive(Default)]
        struct Recorder(std::sync::Mutex<Vec<Option<u64>>>);
        impl datjit_core::ports::DataGenerator for Recorder {
            fn generate_with_options(
                &self,
                _doc: &DdlDocument,
                opts: &GenerateOptions,
            ) -> Result<GeneratedDataSet, DatjitError> {
                self.0.lock().expect("lock").push(opts.max_work);
                Err(DatjitError::Generation("recorded".into()))
            }
        }
        let recorder = Arc::new(Recorder::default());
        let svc = DatjitService::builder()
            .with_generator(recorder.clone())
            .build()
            .expect("build");
        let doc = svc.parse(DOC_YAML).expect("parse");
        let rt = DatjitRuntime::new(svc);

        let _ = rt.generate_document(&doc, &RunOptions::new());
        let _ = rt.generate_document(&doc, &RunOptions::new().with_max_work(1));
        let _ = rt.generate_rows(&RowsRequest {
            max_work: Some(2),
            ..RowsRequest::new(&doc, "User")
        });
        let _ = rt.generate_value(&ValueRequest {
            max_work: Some(3),
            ..ValueRequest::semantic("email")
        });
        assert_eq!(
            *recorder.0.lock().expect("lock"),
            [None, Some(1), Some(2), Some(3)]
        );
    }

    #[test]
    fn runtime_honors_cancellation_flag() {
        let rt = DatjitRuntime::new_default();
        let doc = rt.service().parse(DOC_YAML).expect("parse");
        let cancel = Arc::new(AtomicBool::new(true));

        let err = rt
            .generate_document(&doc, &RunOptions::new().with_cancel(Arc::clone(&cancel)))
            .expect_err("cancelled doc");
        assert_eq!(err.to_string(), "Generation error: cancelled");

        let val_err = rt
            .generate_value(&ValueRequest {
                semantic: Some("email".into()),
                cancel: Some(cancel),
                ..Default::default()
            })
            .expect_err("cancelled value");
        assert_eq!(val_err.to_string(), "Generation error: cancelled");
    }

    #[test]
    fn runtime_normalizes_empty_entity_and_pins_value_volume() {
        let svc = DatjitService::builder()
            .with_volume("value_request", 50)
            .build()
            .expect("build service");
        let rt = DatjitRuntime::new(svc);
        let doc = rt.service().parse(DOC_YAML).expect("parse");

        // Empty entity option in generate_document is normalized to None (all entities generated).
        let ds = rt
            .generate_document(&doc, &RunOptions::new().with_entity(""))
            .expect("empty entity filter normalized");
        assert_eq!(ds.entities.len(), 2);

        // Empty entity name in generate_entity is rejected explicitly.
        let err = rt
            .generate_entity(&doc, "", &RunOptions::new())
            .expect_err("empty entity must fail");
        assert!(matches!(err, DatjitError::UnknownEntity(ref s) if s.is_empty()));

        // Service-level volume override for "value_request" cannot override generate_value's volume 1.
        let val = rt
            .generate_value(&ValueRequest {
                semantic: Some("email".into()),
                seed: Some(7),
                ..Default::default()
            })
            .expect("generate_value with volume override");
        assert!(val.as_str().is_some_and(|s| s.contains('@')));
    }

    #[test]
    fn dirty_rate_reaches_generate_rows_but_never_generate_value() {
        let dirty = DatjitRuntime::new(
            DatjitService::builder()
                .with_dirty_rate(1.0)
                .build()
                .expect("build service"),
        );
        let clean = DatjitRuntime::new_default();
        for seed in 0..8 {
            let mut req = ValueRequest::semantic("email");
            req.seed = Some(seed);
            assert_eq!(
                dirty.generate_value(&req).expect("dirty service"),
                clean.generate_value(&req).expect("clean service")
            );
        }

        let doc = clean.service().parse(DOC_YAML).expect("parse");
        let mut req = RowsRequest::new(&doc, "User");
        let baseline = clean.generate_rows(&req).expect("clean rows");
        req.dirty_rate = Some(1.0);
        assert_ne!(clean.generate_rows(&req).expect("dirty rows"), baseline);
    }

    #[test]
    fn document_compiler_and_compile_fn_work() {
        let rt = DatjitRuntime::new_default();
        let svc = rt.service().clone();
        let compiler = CompileFn(move |src: &str| svc.parse(src));
        assert_send_sync::<CompileFn<fn(&str) -> Result<DdlDocument, DatjitError>>>();

        let doc = compiler.compile(DOC_YAML).expect("compile");
        assert_eq!(doc.domain, "rt_test");
        let ds = rt
            .generate_document(&doc, &RunOptions::new().with_seed(1))
            .expect("generate");
        assert_eq!(ds.entities["Org"].row_count(), 2);
    }
}
